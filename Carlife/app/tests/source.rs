use super::*;
use super::{bridge::Projection as _, projection::Projection};
use crate::{
    config::{Config, TelephonyMode},
    diagnostics::Diagnostics,
    proxy_rpc::car_manager::peer::Peer,
    web::SourceRequest::*,
};
use bytes::Bytes;
use openlife_hu::Command;
use openlife_md::{Contact, InputEvent, PanelInput, TouchPhase::*, service::*};
use tokio::sync::mpsc;

#[cfg(target_os = "linux")]
impl CarManager {
    pub(crate) fn select_loopback_phone(&self, ip: Ipv4Addr) {
        assert!(ip.is_loopback());
        self.video_source().selection.as_mut().unwrap().target = Target::Android { ip, candidate: None };
    }
}

const PHONE: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 101);
const PARAMS: &[u8] = &[0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 1];
const IDR: &[u8] = &[0, 0, 0, 1, 0x65, 2];

struct Rig {
    link: CarManager,
    monitor: Monitor,
    shared: AirPlayServerShared,
    pref: watch::Receiver<Option<Mode>>,
    relay: Option<Relay>,
}
impl Rig {
    fn new(paired: bool, last: Option<Mode>) -> Self {
        static ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let persist_dir = std::env::temp_dir().join(format!("source-{}-{}", std::process::id(), ID.fetch_add(1, Ordering::Relaxed)));
        let link = CarManager::new(Config {
            persist_dir,
            ..Default::default()
        });
        if let Some(last) = last {
            storage::atomic_write_if_changed(
                &link.config().persist_dir.join("projection-source"),
                &serde_json::to_vec(&last).unwrap(),
                true,
            )
            .unwrap();
        }
        let pref = link.install_sources(paired).unwrap();
        Self {
            link,
            monitor: Monitor::new(Diagnostics::new()),
            shared: AirPlayServerShared::new(),
            pref,
            relay: None,
        }
    }
    fn tick(&mut self, after: Duration) {
        self.link
            .drive_source(&self.shared, &self.monitor, Instant::now() + after, &mut self.relay);
    }
    fn start(&mut self) {
        self.link.sources_online();
        self.link.video_activity(true);
        self.tick(Duration::ZERO);
    }
    fn pending_android(&mut self) -> Projection {
        self.link.choose(Connect { ip: PHONE }).unwrap();
        self.start_android()
    }
    fn start_android(&mut self) -> Projection {
        self.tick(Duration::ZERO);
        let id = self
            .link
            .video_source()
            .selection
            .as_ref()
            .unwrap()
            .running
            .as_ref()
            .unwrap()
            .id;
        Projection {
            link: self.link.clone(),
            id,
        }
    }
    fn android(&mut self) -> (Projection, mpsc::Receiver<Command>) {
        let projection = self.pending_android();
        let (tx, rx) = mpsc::channel(32);
        projection.acquired(tx).unwrap();
        (projection, rx)
    }
    fn phase(&self) -> String {
        self.link.source_status().unwrap()["phase"]
            .as_str()
            .unwrap()
            .to_owned()
    }
    fn touch(&self, contacts: &[(u8, openlife_md::TouchPhase)]) {
        let contacts: Vec<_> = contacts
            .iter()
            .map(|&(id, phase)| Contact { id, x: 34, y: 51, phase })
            .collect();
        self.link
            .route_touch(&self.shared, &mut self.link.video_source(), &contacts);
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.link.config().persist_dir).unwrap();
    }
}
fn action(rx: &mut mpsc::Receiver<Command>) -> u32 {
    let Command::Input(InputEvent::Packed(packet)) = rx.try_recv().unwrap() else {
        panic!("expected a packed pointer report")
    };
    packet.action()
}

#[test]
fn first_use_and_legacy_reconnect_never_auto_authorize_android() {
    for (paired, last, phase) in [
        (false, None, "standby"),
        (true, None, "connecting"),
        (true, Some(Mode::Carlife), "discovery"),
        (false, Some(Mode::Carplay), "connecting"),
    ] {
        let mut r = Rig::new(paired, last);
        r.start();
        assert_eq!(r.phase(), phase);
        assert_eq!(r.link.invites(), phase == "connecting");
        r.link.beacon(PHONE, b"CarlifeHost", Instant::now());
        assert_eq!(r.phase(), phase);
        assert!(r.relay.is_none());
        r.tick(CONNECT);
        r.tick(CONNECT);
        assert_eq!(r.phase(), "standby");
        assert!(!r.link.invites());
        assert!(!r.pref.has_changed().unwrap());
    }
}
#[test]
fn manual_discovery_revokes_pending_carplay_invites_and_stale_setup() {
    let mut r = Rig::new(true, None);
    r.start();
    assert!(r.link.invites());
    let late = r.monitor.audio_id();
    r.link.choose(Discover {}).unwrap();
    assert!(!r.link.invites());
    r.link.open_phone(late);
    r.link.record_phone(late);
    r.tick(Duration::ZERO);
    assert_eq!(r.phase(), "discovery");
    assert!(r.link.video_source().owner.is_none());
    r.link.choose(SourceRequest::Cancel {}).unwrap();
    r.tick(Duration::ZERO);
    assert_eq!(r.phase(), "standby");
}

#[test]
fn exact_udp_and_expiring_candidates_are_scoped_to_one_hu() {
    let mut r = Rig::new(false, None);
    r.start();
    let now = Instant::now();
    for ip in [
        Ipv4Addr::LOCALHOST,
        Ipv4Addr::new(192, 168, 50, 2),
        Ipv4Addr::new(192, 168, 50, 0),
        Ipv4Addr::new(192, 168, 50, 255),
        Ipv4Addr::new(10, 0, 0, 3),
    ] {
        assert!(r.link.choose(Connect { ip }).is_err());
        r.link.beacon(ip, b"CarlifeHost", now);
    }
    for bad in [b"CarlifeHost\0".as_slice(), b"CarLifeHost", b"CarlifeHos"] {
        r.link.beacon(PHONE, bad, now);
    }
    assert_eq!(r.link.source_status().unwrap()["candidates"], json!([]));
    r.link.beacon(PHONE, b"CarlifeHost", now);
    r.link
        .beacon(Ipv4Addr::new(192, 168, 50, 102), b"CarlifeHost", now);
    let status = r.link.source_status().unwrap();
    let list = status["candidates"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    let first = list[0]["id"].as_str().unwrap().to_owned();
    {
        let src = r.link.video_source();
        let selection = src.selection.as_ref().unwrap();
        assert_eq!(selection.confirm(&first, now).unwrap(), PHONE);
        assert!(selection.confirm(&first, now + RECONNECT).is_err());
    }
    r.link.video_source().disconnected(&r.link);
    r.start();
    assert!(r.link.choose(Confirm { candidate: first }).is_err());
    assert_eq!(r.phase(), "standby");
}
#[test]
fn full_candidate_list_refreshes_known_phones_and_reclaims_expired_slots() {
    let mut r = Rig::new(false, None);
    let now = Instant::now();
    r.link.beacon(PHONE, b"CarlifeHost", now);
    r.start();
    assert_eq!(r.link.source_status().unwrap()["candidates"], json!([]));
    for host in 101..=109 {
        r.link
            .beacon(Ipv4Addr::new(192, 168, 50, host), b"CarlifeHost", now);
    }
    let status = r.link.source_status().unwrap();
    let first = status["candidates"][0]["id"].as_str().unwrap();
    assert_eq!(status["candidates"].as_array().unwrap().len(), 8);
    let next = Ipv4Addr::new(192, 168, 50, 109);
    r.link
        .beacon(PHONE, b"CarlifeHost", now + Duration::from_secs(10));
    r.link
        .beacon(next, b"CarlifeHost", now + Duration::from_secs(15));
    let status = r.link.source_status().unwrap();
    let list = status["candidates"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0], json!({"id":first,"ip":PHONE}));
    assert_eq!(list[1]["ip"], next.to_string());
    let src = r.link.video_source();
    let selection = src.selection.as_ref().unwrap();
    assert_eq!(
        selection
            .active_candidates(now + Duration::from_secs(30))
            .count(),
        0
    );
}

#[tokio::test]
async fn android_headers_do_not_wait_for_the_source_lock_or_leak_to_a_new_session() {
    let mut r = Rig::new(false, None);
    let mut car = Peer::connect(&r.link).await;
    let first = r.pending_android();
    let mut video = first.video_sink();
    let (done, observed) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let held = r.link.video_source();
        scope.spawn(|| {
            video(0, PARAMS.to_vec());
            done.send(()).unwrap();
        });
        let result = observed.recv_timeout(Duration::from_secs(2));
        drop(held);
        result.expect("preparing parameter sets blocked on the source lock");
    });
    let (tx, _commands) = mpsc::channel(8);
    first.acquired(tx).unwrap();
    video(1, IDR.to_vec());
    assert_eq!(car.expect(VIDEO_DATA).await.body, [PARAMS, IDR].concat());

    r.link.choose(Standby {}).unwrap();
    r.relay.take().unwrap().await.unwrap();
    r.link.relay_ended(Ok(())).unwrap();
    let (next, _commands) = r.android();
    let mut next_video = next.video_sink();
    next_video(2, IDR.to_vec());
    assert!(!r.link.video_source().phone_ready(), "new phone borrowed the old headers");
    video(3, IDR.to_vec());
    assert!(!r.link.video_source().phone_ready(), "stale frame admitted");
    next_video(4, [PARAMS, IDR].concat());
    assert_eq!(car.expect(VIDEO_DATA).await.body, [PARAMS, IDR].concat());
    assert!(!r.link.0.idr_requested.load(Ordering::Acquire));
    video(5, vec![0, 0, 0, 1]);
    assert!(!r.link.0.idr_requested.load(Ordering::Acquire), "old error affected the new stream");
}

#[tokio::test]
async fn first_idr_admission_pause_multitouch_voice_and_gesture_handoff() {
    let mut r = Rig::new(false, None);
    let mut car = Peer::connect(&r.link).await;
    let android = r.pending_android();
    let mut video = android.video_sink();
    video(1, PARAMS.to_vec());
    video(2, IDR.to_vec());
    assert_eq!(r.phase(), "connecting");
    assert!(!r.link.video_source().screen_open());
    let (tx, mut rx) = mpsc::channel(32);
    android.acquired(tx).unwrap();
    assert_eq!(r.phase(), "video");
    r.touch(&[(0, Down)]);
    let mut big = IDR.to_vec();
    big.resize(600_000, 0x55);
    video(3, big);
    assert!(!r.link.video_source().screen_open());
    assert!(!r.pref.has_changed().unwrap());
    r.link.request_idr(&r.shared);
    assert!(matches!(rx.try_recv(),Ok(Command::Raw{service_type:HU_VIDEO_ENCODER_RESET,body}) if body.is_empty()));
    video(4, IDR.to_vec());
    assert_eq!(car.expect(VIDEO_DATA).await.body, [PARAMS, IDR].concat());
    assert_eq!(r.phase(), "streaming");
    assert_eq!(*r.pref.borrow_and_update(), Some(Mode::Carlife));
    r.touch(&[(0, Up)]);
    while let Ok(command) = rx.try_recv() {
        assert!(
            matches!(
                command,
                Command::Raw {
                    service_type: HU_VIDEO_ENCODER_RESET,
                    ..
                }
            ),
            "{command:?}"
        );
    }
    r.link.route_input(&r.shared, PanelInput::VoiceKey(true));
    assert!(matches!(rx.try_recv(), Ok(Command::Input(InputEvent::Key(0x21)))));
    r.touch(&[(3, Down)]);
    r.touch(&[(3, Move), (7, Down)]);
    r.touch(&[(3, Up), (7, Move)]);
    r.touch(&[(7, Move)]);
    r.touch(&[(7, Cancel)]);
    for expected in [0, 0x105, 6, 2, 3] {
        assert_eq!(action(&mut rx), expected);
    }
    assert!(rx.is_empty(), "touch cancel must not release a held voice key");
    r.link.route_input(&r.shared, PanelInput::VoiceKey(false));
    assert!(matches!(rx.try_recv(), Ok(Command::Input(InputEvent::Key(0x22)))));
    r.link.route_input(&r.shared, PanelInput::VoiceKey(true));
    assert!(matches!(rx.try_recv(), Ok(Command::Input(InputEvent::Key(0x21)))));
    r.link.video_activity(false);
    assert!(matches!(rx.try_recv(), Ok(Command::Input(InputEvent::Key(0x22)))));
    assert!(matches!(rx.try_recv(), Ok(Command::Pause)));
    r.tick(CONNECT);
    assert_eq!(r.phase(), "paused");
    r.link.video_activity(true);
    assert!(matches!(rx.try_recv(), Ok(Command::Resume)));
    video(5, vec![0, 0, 0, 1, 0x41, 3]);
    assert_eq!(r.phase(), "video");
    video(6, IDR.to_vec());
    assert_eq!(r.phase(), "streaming");
    assert!(!r.pref.has_changed().unwrap());
    r.link.route_input(&r.shared, PanelInput::VoiceKey(false));
    assert!(rx.is_empty(), "resume must not duplicate the release sent on pause");
    r.touch(&[(3, Down)]);
    r.touch(&[(3, Move), (7, Down)]);
    assert_eq!(action(&mut rx), 0);
    assert_eq!(action(&mut rx), 0x105);
    r.link.choose(Carplay {}).unwrap();
    assert!(rx.is_closed());
    assert!(!r.link.invites());
    r.tick(Duration::ZERO);
    assert!(!r.link.invites());
    r.relay.take().unwrap().await.unwrap();
    r.link.relay_ended(Ok(())).unwrap();
    r.tick(Duration::ZERO);
    assert!(r.link.invites());
    let owner = r.monitor.audio_id();
    r.link.record_phone(owner);
    r.link.phone_screen_started(owner, 1);
    r.link
        .phone_video(owner, 1, Bytes::from_static(IDR), 55, true);
    assert_eq!(*r.pref.borrow_and_update(), Some(Mode::Carplay));
    video(7, IDR.to_vec());
    android.stopped();
    assert_eq!(r.link.video_source().owner, Some(owner));
    assert!(r.link.video_source().suppress_touch);
    r.touch(&[(3, Up), (7, Move)]);
    assert!(r.link.video_source().suppress_touch);
    r.touch(&[(7, Up)]);
    assert!(!r.link.video_source().suppress_touch);
    r.touch(&[(3, Down)]);
    assert!(r.link.video_source().touch_held);
}
#[tokio::test]
async fn carplay_discovery_cancel_stale_callbacks_and_latest_choice_during_release() {
    let mut r = Rig::new(true, None);
    let _car = Peer::connect(&r.link).await;
    r.tick(Duration::ZERO);
    let old = r.monitor.audio_id();
    r.link.open_phone(old);
    r.link.record_phone(old);
    r.link.phone_screen_started(old, 1);
    r.link.phone_video(old, 1, Bytes::from_static(IDR), 1, true);
    for cancel in [true, false] {
        r.link.choose(Discover {}).unwrap();
        assert_eq!(r.phase(), "discovery");
        if cancel {
            r.link.choose(SourceRequest::Cancel {}).unwrap();
        } else {
            r.tick(CONNECT);
        }
        assert_eq!(r.phase(), "streaming");
    }
    let (android, _) = r.android();
    r.link.open_phone(old);
    r.link.record_phone(old);
    assert!(!r.link.release_phone(old));
    assert!(!r.link.diagnostics_allowed());
    assert!(r.link.video_source().owner.is_none());
    r.link.choose(Carplay {}).unwrap();
    r.link.choose(Standby {}).unwrap();
    r.tick(Duration::ZERO);
    assert!(!r.link.invites());
    android.stopped();
    r.relay.take().unwrap().await.unwrap();
    r.link.relay_ended(Ok(())).unwrap();
    r.tick(Duration::ZERO);
    assert_eq!(r.phase(), "standby");
    r.link.choose(Carplay {}).unwrap();
    r.tick(Duration::ZERO);
    r.link.record_phone(old);
    assert!(r.link.video_source().owner.is_none());
    let new = r.monitor.audio_id();
    r.link.record_phone(new);
    assert!(!r.link.release_phone(old));
    assert_eq!(r.link.video_source().owner, Some(new));
    r.link.phone_screen_started(new, 2);
    r.link.phone_video(new, 2, Bytes::from_static(IDR), 2, true);
    assert!(r.link.release_phone(new));
    r.tick(RECONNECT);
    r.tick(RECONNECT);
    assert_eq!(r.phase(), "standby");
}

#[tokio::test]
async fn discovery_keeps_a_live_iphone_but_stops_paging_if_it_disconnects() {
    let mut r = Rig::new(true, None);
    let _car = Peer::connect(&r.link).await;
    r.tick(Duration::ZERO);
    let owner = r.monitor.audio_id();
    r.link.record_phone(owner);
    r.link.phone_screen_started(owner, 1);
    r.link
        .phone_video(owner, 1, Bytes::from_static(IDR), 1, true);
    r.link.choose(Discover {}).unwrap();
    assert_eq!(r.link.source_status().unwrap()["current"], "carplay");
    assert!(r.link.release_phone(owner));
    r.tick(Duration::ZERO);
    assert_eq!(r.phase(), "discovery");
    assert!(!r.link.invites());
    r.link.record_phone(r.monitor.audio_id());
    assert!(r.link.video_source().owner.is_none());
}

#[tokio::test]
async fn paused_carplay_keeps_record_ownership_until_the_first_idr() {
    let mut r = Rig::new(true, None);
    let _car = Peer::connect(&r.link).await;
    r.tick(Duration::ZERO);
    r.link.video_activity(false);
    let owner = r.monitor.audio_id();
    r.link.record_phone(owner);
    r.link.phone_screen_started(owner, 1);
    r.tick(CONNECT + RECONNECT);
    assert_eq!(r.phase(), "paused");
    r.link.video_activity(true);
    r.link
        .phone_video(owner, 1, Bytes::from_static(IDR), 55, true);
    assert_eq!(r.phase(), "streaming");
    assert_eq!(*r.pref.borrow_and_update(), Some(Mode::Carplay));
}

#[tokio::test]
async fn pending_and_muted_calls_and_probes_keep_the_current_phone() {
    use crate::audio::{Role, audio_proxy::Player};
    use catplay_carplay::audio::{AudioPlayer, AudioPlayerEvent, AudioStreamBasicDescription, RingBuffer};
    for mode in [TelephonyMode::Auto, TelephonyMode::Muted] {
        let mut r = Rig::new(true, None);
        let _car = Peer::connect(&r.link).await;
        r.tick(Duration::ZERO);
        let owner = r.monitor.audio_id();
        r.link.record_phone(owner);
        r.link.0.next_call.send_replace(mode);
        let fmt = AudioStreamBasicDescription::fill_pcm(16000, 16, 16, 1, false);
        let mut player = Player::new(r.link.clone(), owner, 15, Role::Telephony, fmt, r.monitor.clone());
        let (mut tx, rx) = RingBuffer::<i16>::spsc(4096);
        player.init(rx, fmt).unwrap();
        tx.write(&[22; 320]);
        player.on_event(AudioPlayerEvent::Start);
        assert!(r.link.choose(Connect { ip: PHONE }).is_err());
        r.link.drive_audio().unwrap();
        assert!(r.link.choose(Standby {}).is_err());
        assert_eq!(r.link.video_source().owner, Some(owner));
    }
    let mut r = Rig::new(true, None);
    let _car = Peer::connect(&r.link).await;
    r.tick(Duration::ZERO);
    let (tx, _rx) = tokio::sync::oneshot::channel();
    r.link
        .begin_audio_probe(crate::web::AudioProbe::MediaMic, "busy".into(), tx, r.monitor.clone());
    assert!(r.link.probe_running());
    assert!(r.link.choose(Connect { ip: PHONE }).is_err());
    assert!(r.link.invites());
}

#[tokio::test]
async fn switching_to_standby_with_no_iap2_closes_the_hud_test() {
    use crate::web::DiagnosticAction;
    let mut r = Rig::new(true, None);
    let mut car = Peer::connect(&r.link).await;
    r.tick(Duration::ZERO);
    let (tx, rx) = mpsc::channel(1);
    let worker = tokio::spawn(r.link.clone().diagnostics(rx, r.monitor.clone()));
    let (reply, result) = tokio::sync::oneshot::channel();
    tx.send(DiagnosticAction::TestHud { reply }).await.unwrap();
    assert_eq!(car.expect(MODULE_STATUS).await.body, [8, 1, 18, 4, 8, 2, 16, 1]);
    r.link.choose(Standby {}).unwrap();
    r.tick(Duration::ZERO);
    assert_eq!(r.phase(), "switching");
    let (reply, pending) = tokio::sync::oneshot::channel();
    tx.send(DiagnosticAction::RecordCh5 { reply })
        .await
        .unwrap();
    assert!(
        pending
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("正在切换投屏源")
    );
    r.link.expire_diagnostic_hud().unwrap();
    let end = car.expect(MODULE_STATUS).await;
    assert_eq!(
        end.body,
        openlife_md::proto::module_status(openlife_md::proto::NAVI_MODULE, openlife_md::proto::MODULE_IDLE)
    );
    r.tick(Duration::ZERO);
    assert_eq!(r.phase(), "standby");
    let error = tokio::time::timeout(Duration::from_millis(500), result)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.to_string(), "手机切换已结束 HUD 测试");
    drop(tx);
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn paused_start_does_not_consume_the_first_frame_deadline_and_overflow_needs_confirmation() {
    let mut r = Rig::new(false, None);
    let _car = Peer::connect(&r.link).await;
    r.link.video_activity(false);
    let (android, mut rx) = r.android();
    assert!(matches!(rx.try_recv(), Ok(Command::Pause)));
    r.tick(CONNECT);
    assert_eq!(r.phase(), "paused");
    r.link.video_activity(true);
    assert!(matches!(rx.try_recv(), Ok(Command::Resume)));
    r.tick(FIRST_FRAME);
    assert_eq!(r.phase(), "switching");
    assert!(!r.pref.has_changed().unwrap());
    android.stopped();
    r.relay.take().unwrap().await.unwrap();
    r.link.relay_ended(Ok(())).unwrap();
    assert_eq!(r.phase(), "standby");
    let (again, _rx) = r.android();
    let mut video = again.video_sink();
    video(1, IDR.to_vec());
    assert!(!r.link.video_source().screen_open());
    video(2, [PARAMS, IDR].concat());
    assert_eq!(r.phase(), "streaming");
    again.stopped();
    r.relay.take();
    r.link
        .relay_ended(Err(NativeError::Overflow.into()))
        .unwrap();
    r.tick(Duration::ZERO);
    assert!(r.relay.is_none());
    assert_eq!(r.phase(), "discovery");
    r.tick(RECONNECT);
    assert_eq!(r.phase(), "standby");
    assert!(r.link.ready());
}

#[tokio::test]
async fn reset_invalidates_a_pending_save_and_legacy_pairing_preference() {
    let mut r = Rig::new(true, Some(Mode::Carplay));
    let _car = Peer::connect(&r.link).await;
    let store = std::sync::Arc::new(Preferences::new(&r.link));
    let path = r.link.config().persist_dir.join("projection-source");
    let (android, _rx) = r.android();
    android.video_sink()(0, [PARAMS, IDR].concat());
    assert!(r.pref.has_changed().unwrap());
    // A scheduler delay can leave the save pending beyond the factory reset.
    let writer = tokio::spawn(store.clone().run(r.pref.clone()));
    store.reset(&r.link, true).unwrap();
    r.relay.take().unwrap().await.unwrap();
    r.link.relay_ended(Ok(())).unwrap();
    r.link.sources_online();
    r.tick(Duration::ZERO);
    assert!(!r.link.invites());
    assert_eq!(r.phase(), "standby");
    r.link.video_source().selection.take();
    writer.await.unwrap().unwrap();
    assert!(!path.exists());
}

#[tokio::test]
async fn manual_carplay_renews_pending_windows_only() {
    let mut r = Rig::new(true, None);
    let _car = Peer::connect(&r.link).await;
    r.tick(Duration::ZERO);
    for window in [CONNECT, RECONNECT] {
        {
            let mut source = r.link.video_source();
            let deadline = source
                .selection
                .as_mut()
                .unwrap()
                .deadline
                .as_mut()
                .unwrap();
            assert!(*deadline <= Instant::now() + window);
            *deadline = Instant::now() + Duration::from_millis(50);
        }
        r.link.choose(Carplay {}).unwrap();
        r.tick(CONNECT - Duration::from_secs(1));
        assert!(r.link.invites());
        let owner = r.monitor.audio_id();
        r.link.record_phone(owner);
        r.link.phone_screen_started(owner, 1);
        r.link
            .phone_video(owner, 1, Bytes::from_static(IDR), 1, true);
        r.link.choose(Carplay {}).unwrap();
        r.tick(CONNECT + RECONNECT);
        assert_eq!(r.phase(), "streaming");
        assert!(r.link.release_phone(owner));
    }
}

#[tokio::test]
async fn repeated_confirm_preserves_the_attempt_but_a_new_broadcast_can_reuse_the_ip() {
    let mut r = Rig::new(false, None);
    let _car = Peer::connect(&r.link).await;
    let announce = |link: &CarManager, now| {
        link.beacon(PHONE, b"CarlifeHost", now);
        link.source_status().unwrap()["candidates"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let candidate = announce(&r.link, Instant::now());
    let confirm = || Confirm {
        candidate: candidate.clone(),
    };
    r.link.choose(confirm()).unwrap();
    // A dead phone must be retryable while its Native grant is outstanding.
    let pending = r.start_android();
    pending.stopped();
    r.link.choose(confirm()).unwrap();
    assert_eq!(r.phase(), "switching");
    r.relay.take();
    r.link
        .relay_ended(Err("phone EOF before grant".into()))
        .unwrap();
    let android = r.start_android();
    assert_ne!(android.id, pending.id);
    r.link.choose(confirm()).unwrap();
    let (tx, rx) = mpsc::channel(8);
    android.acquired(tx).unwrap();
    assert_eq!(r.link.source_status().unwrap()["passthrough"], true);
    android.video_sink()(1, [PARAMS, IDR].concat());
    r.link.choose(confirm()).unwrap();
    assert_eq!(r.phase(), "streaming");
    assert!(!rx.is_closed());

    // EOF stops the HU before the MD's six reset frames have completed.
    android.stopped();
    assert_eq!(r.phase(), "switching");
    r.link.choose(confirm()).unwrap();
    r.tick(Duration::ZERO);
    assert_eq!(r.phase(), "switching");
    r.relay.take();
    r.link.relay_ended(Err("phone EOF".into())).unwrap();
    let retry = r.start_android();
    assert_ne!(android.id, retry.id);
    let (tx, rx) = mpsc::channel(8);
    retry.acquired(tx).unwrap();
    retry.video_sink()(1, [PARAMS, IDR].concat());
    assert_eq!(r.phase(), "streaming");

    let next = announce(&r.link, Instant::now() + RECONNECT);
    assert!(r.link.choose(confirm()).is_err());
    r.link.choose(Confirm { candidate: next }).unwrap();
    assert!(rx.is_closed());
    assert_eq!(r.phase(), "switching");
    assert_eq!(r.link.source_status().unwrap()["passthrough"], false);
}

#[tokio::test]
async fn android_forwards_standalone_voice_releases_and_separate_press_only_events() {
    use openlife_md::input::{KEY_VR_START, KEY_VR_STOP};
    let mut r = Rig::new(false, None);
    let mut car = Peer::connect(&r.link).await;
    let (android, mut rx) = r.android();
    android.video_sink()(1, [PARAMS, IDR].concat());
    for (index, key) in [KEY_VR_STOP, KEY_VR_START, KEY_VR_START]
        .into_iter()
        .enumerate()
    {
        if index == 2 {
            // Outside OpenLife's 500 ms debounce, with no release in between.
            tokio::time::sleep(Duration::from_millis(510)).await;
        }
        let event = InputEvent::Key(key);
        car.send(event.service_type(), &event.encode()).await;
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match rx.recv().await.unwrap() {
                    Command::Raw {
                        service_type: HU_VIDEO_ENCODER_RESET,
                        body,
                    } if body.is_empty() => continue,
                    Command::Input(InputEvent::Key(k)) => break assert_eq!(k, key),
                    other => panic!("unexpected Android command {other:?}"),
                }
            }
        })
        .await
        .unwrap();
    }
    r.link.choose(Standby {}).unwrap();
    r.relay.take().unwrap().await.unwrap();
    r.link.relay_ended(Ok(())).unwrap();
    let (next, commands) = r.android();
    next.video_sink()(2, [PARAMS, IDR].concat());
    r.link.route_input(&r.shared, PanelInput::VoiceKey(false));
    assert!(commands.is_empty());
}

#[tokio::test]
async fn diagnostics_distinguish_android_from_another_hardware_test() {
    use crate::web::DiagnosticAction;
    let r = Rig::new(false, None);
    let _car = Peer::connect(&r.link).await;
    let (tx, rx) = mpsc::channel(1);
    let worker = tokio::spawn(r.link.clone().diagnostics(rx, r.monitor.clone()));
    let (reply, _result) = tokio::sync::oneshot::channel();
    r.link
        .begin_audio_probe(crate::web::AudioProbe::MediaMic, "busy".into(), reply, r.monitor.clone());
    let (reply, result) = tokio::sync::oneshot::channel();
    tx.send(DiagnosticAction::TestHud { reply }).await.unwrap();
    assert_eq!(result.await.unwrap().unwrap_err().to_string(), "已有硬件测试正在运行");
    drop(tx);
    worker.await.unwrap().unwrap();

    let mut r = Rig::new(false, None);
    let _car = Peer::connect(&r.link).await;
    let (_android, _commands) = r.android();
    let (tx, rx) = mpsc::channel(1);
    let worker = tokio::spawn(r.link.clone().diagnostics(rx, r.monitor.clone()));
    let (reply, result) = tokio::sync::oneshot::channel();
    tx.send(DiagnosticAction::RecordCh5 { reply })
        .await
        .unwrap();
    assert!(
        result
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("无线 CarLife")
    );
    drop(tx);
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn voice_release_suppression_does_not_survive_car_disconnect() {
    let mut r = Rig::new(false, None);
    let car = Peer::connect(&r.link).await;
    let (phone, _commands) = r.android();
    phone.video_sink()(1, [PARAMS, IDR].concat());
    r.link.route_input(&r.shared, PanelInput::VoiceKey(true));
    drop(car);
    r.link.reset_session();
    r.relay.take();
    r.link.relay_ended(Ok(())).unwrap();

    let _new_car = Peer::connect(&r.link).await;
    let (next, mut commands) = r.android();
    next.video_sink()(2, [PARAMS, IDR].concat());
    r.link.route_input(&r.shared, PanelInput::VoiceKey(false));
    assert!(matches!(
        commands.try_recv(),
        Ok(Command::Input(InputEvent::Key(openlife_md::input::KEY_VR_STOP)))
    ));
}
