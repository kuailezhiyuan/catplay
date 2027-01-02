use crate::{
    config::{Config, HangupRecoveryConfig, HangupRecoveryMode, MainAudioRecoveryAction},
    diagnostics::Diagnostics,
    monitor::Monitor,
    proxy_rpc::{car_manager::CarManager, rx_bridge::Receiver},
    test_support::UnusedMfi,
};
use async_trait::async_trait;
use catplay_carplay::{
    carplay_rx::AirPlayReceiverSink,
    modes::{
        AirPlayModeState, AppState, ChangeModes, EntityEnum, Resource, ResourceConstraint, ResourceID, ResourceState,
        ResourceTransferPriority, ResourceTransferType, SpeechMode, SpeechState,
    },
    rtsp_frame::{HttpStatus, RtspError, RtspFuture, RtspMethod, RtspQueue, RtspRequest, RtspResponse, RtspResult},
};
use catplay_util::AsyncShutdown;
use std::{sync::Arc, time::Duration};

#[derive(Default)]
struct MockSession {
    calls: std::sync::Mutex<Vec<Resource>>,
    fail_on_call: usize,
    fail_error: std::sync::Mutex<Option<RtspError>>,
    gate: tokio::sync::Mutex<()>,
    notify: tokio::sync::Notify,
}

impl MockSession {
    fn new(fail_on_call: usize) -> Arc<Self> {
        Arc::new(Self {
            fail_on_call,
            ..Default::default()
        })
    }

    fn with_error(fail_on_call: usize, error: RtspError) -> Arc<Self> {
        Arc::new(Self {
            fail_on_call,
            fail_error: std::sync::Mutex::new(Some(error)),
            ..Default::default()
        })
    }

    fn take_calls(&self) -> Vec<Resource> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl catplay_carplay::carplay_rx::AirPlayReceiverHandle for MockSession {
    fn media_clock(&self) -> catplay_carplay::clock::MediaClockBox {
        unreachable!()
    }
    fn send_command(&self, command: catplay_carplay::msg::Command) -> RtspResult<RtspFuture> {
        if let catplay_carplay::msg::Command::HidSendReport(report) = command {
            panic!("unexpected HidSendReport during MainAudio recovery: {}", report.uuid);
        }
        let (queue, drain) = RtspQueue::new();
        drain.feed(RtspResponse::new(None, HttpStatus::Ok));
        Ok(queue.request(RtspRequest::new(RtspMethod::Post, "/command")))
    }
    fn send_command_and_forget(&self, _: catplay_carplay::msg::Command) {}
    fn send_hid_report(&self, _: std::time::Instant, _: &catplay_carplay::msg::HidDevice, _: &[u8]) {}
    fn send_iap2(&self, _: catplay_csm::decoder::CsmPacketBox) {}
    fn request_keyframe(&self) {}
    fn request_display_keyframe(&self, _: &str) {}
    fn request_ui(&self, _: &str) {}
    fn close(&self, _: RtspError) {}
    fn iface(&self) -> &str {
        "wlan0"
    }
    fn is_wireless(&self) -> bool {
        true
    }
    fn is_car(&self) -> bool {
        true
    }
    fn is_mirroring(&self) -> bool {
        false
    }
    async fn change_modes(&self, _: ChangeModes) -> RtspResult<AirPlayModeState> {
        unreachable!()
    }
    async fn change_resource_mode(&self, resource: Resource) -> RtspResult<AirPlayModeState> {
        let _guard = self.gate.lock().await;
        let idx = {
            let mut calls = self.calls.lock().unwrap();
            calls.push(resource);
            calls.len()
        };
        self.notify.notify_waiters();
        if self.fail_on_call == idx {
            let err = self.fail_error.lock().unwrap().clone().unwrap_or(RtspError::Closed);
            return Err(err);
        }
        Ok(AirPlayModeState::default())
    }
    async fn change_app_state(&self, _: AppState) -> RtspResult<AirPlayModeState> {
        unreachable!()
    }
}

fn mode_state(phone_call: EntityEnum, speech_entity: EntityEnum, speech_mode: SpeechMode) -> AirPlayModeState {
    let mut state = AirPlayModeState::default();
    state.screen = ResourceState::ControllerHas;
    state.main_audio = ResourceState::ControllerHas;
    state.phone_call = phone_call;
    state.speech = SpeechState {
        entity: speech_entity,
        mode: speech_mode,
    };
    state
}

fn car_with_receiver(diagnostics: Arc<Diagnostics>, session: Arc<MockSession>) -> (CarManager, Receiver) {
    let monitor = Monitor::new(diagnostics);
    let link = CarManager::new(Config::default());
    link.0.ready.store(true, std::sync::atomic::Ordering::Release);
    link.0.video_ready.store(true, std::sync::atomic::Ordering::Release);
    link.start_control(monitor.clone());
    let mut receiver = Receiver::new(monitor, Arc::new(UnusedMfi), Arc::new(Config::default()), link.control());
    receiver.init(session).unwrap();
    (link, receiver)
}

async fn wait_for_idle(link: &CarManager) {
    tokio::time::timeout(Duration::from_secs(1), async {
        while !link.0.main_audio_recovery.is_idle() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("main audio recovery returned to Idle");
}

#[tokio::test(flavor = "current_thread")]
async fn default_hangup_uses_take_zero_ms_even_when_siri_or_call_turn_is_active() {
    let diagnostics = Diagnostics::new();
    diagnostics.set_debug(true);
    let session = MockSession::new(0);
    let (link, mut receiver) = car_with_receiver(diagnostics.clone(), session.clone());
    assert_eq!(link.hangup_recovery().mode, HangupRecoveryMode::Take);
    assert_eq!(link.hangup_recovery().delay_ms, 0);
    receiver.on_initial_setup().await.unwrap();
    receiver.on_record().await.unwrap();

    // 1. Repeated idle, standalone Siri, and Accessory-only transitions never trigger recovery.
    for state in [
        mode_state(EntityEnum::None, EntityEnum::None, SpeechMode::None),
        mode_state(EntityEnum::None, EntityEnum::Controller, SpeechMode::Speaking),
        mode_state(EntityEnum::None, EntityEnum::None, SpeechMode::None),
        mode_state(EntityEnum::Accessory, EntityEnum::None, SpeechMode::None),
        mode_state(EntityEnum::None, EntityEnum::None, SpeechMode::None),
    ] {
        receiver.on_modes(&state).await;
    }
    tokio::task::yield_now().await;
    assert!(session.take_calls().is_empty());
    assert!(link.0.main_audio_recovery.is_idle());

    // 2. Controller -> None while Siri is still active AND a non-muted call turn is still present
    // still dispatches Take(UserInitiated, Anytime, Anytime) -> Untake immediately.
    let phone = link.0.video_source.lock().unwrap().owner.expect("active phone owner");
    let call_format = catplay_carplay::audio::AudioStreamBasicDescription::fill_pcm(16000, 16, 16, 1, false);
    let mut call_player = crate::audio::audio_proxy::Player::new(
        link.clone(),
        phone,
        9,
        crate::audio::Role::Telephony,
        call_format,
        Monitor::new(diagnostics.clone()),
    );
    let (mut call_pcm, call_consumer) = catplay_carplay::audio::RingBuffer::spsc(1024);
    <crate::audio::audio_proxy::Player as catplay_carplay::audio::AudioPlayer>::init(
        &mut call_player,
        call_consumer,
        call_format,
    )
    .unwrap();
    call_pcm.write(&[42; 320]);
    <crate::audio::audio_proxy::Player as catplay_carplay::audio::AudioPlayer>::on_event(
        &mut call_player,
        catplay_carplay::audio::AudioPlayerEvent::Start,
    );
    assert!(link.active_carplay_phone().is_err(), "non-muted call turn should still block manual check");
    receiver
        .on_modes(&mode_state(EntityEnum::Controller, EntityEnum::Controller, SpeechMode::Speaking))
        .await;
    tokio::time::timeout(
        Duration::from_millis(50),
        receiver.on_modes(&mode_state(EntityEnum::None, EntityEnum::Controller, SpeechMode::Speaking)),
    )
    .await
    .expect("on_modes must not block");

    tokio::time::timeout(Duration::from_secs(1), async {
        while session.take_calls().len() < 2 {
            session.notify.notified().await;
        }
    })
    .await
    .expect("take_audio and untake_audio completed immediately despite Siri and call turn");
    wait_for_idle(&link).await;
    drop(call_player);

    // 3. Repeated idle does not re-trigger.
    receiver
        .on_modes(&mode_state(EntityEnum::None, EntityEnum::None, SpeechMode::None))
        .await;
    tokio::task::yield_now().await;

    let calls = session.take_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].resource_id, ResourceID::MainAudio);
    assert_eq!(calls[0].transfer_type, ResourceTransferType::Take);
    assert_eq!(calls[0].transfer_priority, Some(ResourceTransferPriority::UserInitiated));
    assert_eq!(calls[0].take_constraint, Some(ResourceConstraint::Anytime));
    assert_eq!(calls[0].borrow_constraint, Some(ResourceConstraint::Anytime));
    assert_eq!(calls[0].unborrow_constraint, None);
    assert_eq!(calls[1].resource_id, ResourceID::MainAudio);
    assert_eq!(calls[1].transfer_type, ResourceTransferType::Untake);
    assert!(phone != 0);

    let tl = diagnostics.timeline_snapshot()["events"].clone();
    let events = tl.as_array().unwrap();
    assert!(events.iter().any(|e| {
        e["event"] == "main_audio.recovery"
            && e["fields"]["source"] == "hangup"
            && e["fields"]["step"] == "take_audio"
            && e["fields"]["ok"] == true
    }));
    assert!(events.iter().any(|e| {
        e["event"] == "main_audio.recovery"
            && e["fields"]["source"] == "hangup"
            && e["fields"]["step"] == "untake_audio"
            && e["fields"]["ok"] == true
    }));
    let rec = diagnostics.status()["sections"]["main_audio_recovery"].clone();
    assert_eq!(rec["source"], "hangup");
    assert_eq!(rec["mode"], "take");
    assert_eq!(rec["delay_ms"], 0);
    assert_eq!(rec["result"], "ok");
    assert_eq!(rec["steps"]["acquire"]["step"], "take_audio");
    assert_eq!(rec["steps"]["acquire"]["ok"], true);
    assert_eq!(rec["steps"]["release"]["step"], "untake_audio");
    assert_eq!(rec["steps"]["release"]["ok"], true);
    drop(link);
}

#[tokio::test(flavor = "current_thread")]
async fn hangup_edge_triggers_only_on_controller_to_non_controller() {
    let diagnostics = Diagnostics::new();
    let session = MockSession::new(0);
    let (link, mut receiver) = car_with_receiver(diagnostics, session.clone());
    receiver.on_initial_setup().await.unwrap();
    receiver.on_record().await.unwrap();

    // Controller -> Controller does not trigger.
    receiver.on_modes(&mode_state(EntityEnum::Controller, EntityEnum::None, SpeechMode::None)).await;
    receiver.on_modes(&mode_state(EntityEnum::Controller, EntityEnum::Controller, SpeechMode::Speaking)).await;
    tokio::task::yield_now().await;
    assert!(session.take_calls().is_empty());

    // Controller -> Accessory DOES trigger (phone_call != None stayed true).
    receiver.on_modes(&mode_state(EntityEnum::Accessory, EntityEnum::None, SpeechMode::None)).await;
    tokio::time::timeout(Duration::from_secs(1), async {
        while session.take_calls().len() < 2 {
            session.notify.notified().await;
        }
    })
    .await
    .expect("Controller -> Accessory triggered recovery");
    wait_for_idle(&link).await;

    // Accessory -> None does NOT trigger a second recovery.
    receiver.on_modes(&mode_state(EntityEnum::None, EntityEnum::None, SpeechMode::None)).await;
    tokio::task::yield_now().await;
    assert_eq!(session.take_calls().len(), 2, "Accessory -> None must not trigger recovery");
}

#[tokio::test(flavor = "current_thread")]
async fn phone_switch_and_disconnect_do_not_trigger_hangup_recovery() {
    let diagnostics = Diagnostics::new();
    let session1 = MockSession::new(0);
    let (link, mut receiver1) = car_with_receiver(diagnostics.clone(), session1.clone());
    receiver1.on_initial_setup().await.unwrap();
    receiver1.on_record().await.unwrap();

    // Phone 1 is in an active call, then disconnects without ever sending phone_call=None.
    receiver1
        .on_modes(&mode_state(EntityEnum::Controller, EntityEnum::None, SpeechMode::None))
        .await;
    receiver1.shutdown().await;
    tokio::task::yield_now().await;
    assert!(session1.take_calls().is_empty());
    assert!(link.0.main_audio_recovery.is_idle());

    // Phone 2 connects and starts with idle phone_call=None.
    let session2 = MockSession::new(0);
    let mut receiver2 = Receiver::new(
        Monitor::new(diagnostics),
        Arc::new(UnusedMfi),
        Arc::new(Config::default()),
        link.control(),
    );
    receiver2.init(session2.clone()).unwrap();
    receiver2.on_initial_setup().await.unwrap();
    receiver2.on_record().await.unwrap();
    receiver2
        .on_modes(&mode_state(EntityEnum::None, EntityEnum::None, SpeechMode::None))
        .await;
    tokio::task::yield_now().await;
    assert!(session2.take_calls().is_empty());
    assert!(link.0.main_audio_recovery.is_idle());
}

#[tokio::test(flavor = "current_thread")]
async fn manual_take_and_borrow_recovery_are_serialized_and_complete_after_http_drop() {
    let diagnostics = Diagnostics::new();
    let monitor = Monitor::new(diagnostics.clone());
    let session = MockSession::new(0);
    let (link, mut receiver) = car_with_receiver(diagnostics.clone(), session.clone());
    link.0.next_hangup_recovery.send_replace(HangupRecoveryConfig {
        mode: HangupRecoveryMode::Borrow,
        delay_ms: 0,
    });
    receiver.on_initial_setup().await.unwrap();
    receiver.on_record().await.unwrap();

    // Hold the gate so manual Borrow holds InFlight while Take is rejected cleanly.
    let guard = session.gate.lock().await;
    let first = link.diagnostic_recover_main_audio(&monitor, MainAudioRecoveryAction::Borrow);
    tokio::pin!(first);
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut first).await.is_err());

    let busy = link
        .diagnostic_recover_main_audio(&monitor, MainAudioRecoveryAction::Take)
        .await
        .unwrap_err();
    assert!(busy.to_string().contains("已有 CarPlay 主音频恢复正在运行"), "{busy}");
    drop(guard);

    first.await.expect("manual borrow/unborrow completed");
    assert!(link.0.main_audio_recovery.is_idle());
    let calls = session.take_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].transfer_type, ResourceTransferType::Borrow);
    assert_eq!(calls[1].transfer_type, ResourceTransferType::Unborrow);

    // Dropping the HTTP waiter mid-flight does not abort untake_audio.
    let guard = session.gate.lock().await;
    let manual = link.diagnostic_recover_main_audio(&monitor, MainAudioRecoveryAction::Take);
    assert!(tokio::time::timeout(Duration::from_millis(50), manual).await.is_err());
    drop(guard);
    tokio::time::timeout(Duration::from_secs(1), async {
        while session.take_calls().len() < 4 {
            session.notify.notified().await;
        }
    })
    .await
    .expect("manual take/untake completed even after HTTP waiter dropped");
    wait_for_idle(&link).await;
}

#[tokio::test(flavor = "current_thread")]
async fn recovery_always_sends_release_when_acquire_fails_and_records_both_steps() {
    let diagnostics = Diagnostics::new();
    diagnostics.set_debug(true);
    let monitor = Monitor::new(diagnostics.clone());
    let session = MockSession::with_error(
        1,
        RtspError::UnexpectedState("changeModes has no params at status = 0".into()),
    );
    let (link, mut receiver) = car_with_receiver(diagnostics.clone(), session.clone());
    link.0.next_hangup_recovery.send_replace(HangupRecoveryConfig {
        mode: HangupRecoveryMode::Borrow,
        delay_ms: 0,
    });
    receiver.on_initial_setup().await.unwrap();
    receiver.on_record().await.unwrap();

    let err = link
        .diagnostic_recover_main_audio(&monitor, MainAudioRecoveryAction::Borrow)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("BorrowMainAudio 失败"), "{err}");
    assert!(err.to_string().contains("no params at status = 0"), "{err}");
    assert!(err.to_string().contains("UnborrowMainAudio 成功"), "{err}");
    assert!(link.0.main_audio_recovery.is_idle());
    let calls = session.take_calls();
    assert_eq!(calls.len(), 2, "release must still be sent after acquire error");
    assert_eq!(calls[0].transfer_type, ResourceTransferType::Borrow);
    assert_eq!(calls[1].transfer_type, ResourceTransferType::Unborrow);
    let rec = diagnostics.status()["sections"]["main_audio_recovery"].clone();
    assert_eq!(rec["result"], "error");
    assert_eq!(rec["main_audio"], "ControllerHas");
    assert_eq!(rec["steps"]["acquire"]["step"], "borrow_audio");
    assert_eq!(rec["steps"]["acquire"]["ok"], false);
    assert_eq!(rec["steps"]["release"]["step"], "unborrow_audio");
    assert_eq!(rec["steps"]["release"]["ok"], true);
    let log_text = diagnostics.export()["log"]["text"].as_str().unwrap_or("").to_string();
    assert!(log_text.contains("BorrowMainAudio MainAudio (manual)"), "{log_text}");
    let tl = diagnostics.timeline_snapshot()["events"].clone();
    let events = tl.as_array().unwrap();
    assert!(events.iter().any(|e| {
        e["event"] == "main_audio.recovery"
            && e["fields"]["step"] == "borrow_audio"
            && e["fields"]["ok"] == false
    }));
    assert!(events.iter().any(|e| {
        e["event"] == "main_audio.recovery"
            && e["fields"]["step"] == "unborrow_audio"
            && e["fields"]["ok"] == true
    }));

    // Failed untake_audio via manual action logs manual context, records both steps, and returns to Idle.
    let session2 = MockSession::new(2);
    let (link2, mut receiver2) = car_with_receiver(diagnostics.clone(), session2.clone());
    receiver2.on_initial_setup().await.unwrap();
    receiver2.on_record().await.unwrap();
    let err = link2
        .diagnostic_recover_main_audio(&monitor, MainAudioRecoveryAction::Take)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("TakeMainAudio 成功"), "{err}");
    assert!(err.to_string().contains("UntakeMainAudio 失败"), "{err}");
    assert!(link2.0.main_audio_recovery.is_idle());
    let calls2 = session2.take_calls();
    assert_eq!(calls2.len(), 2);
    assert_eq!(calls2[0].transfer_type, ResourceTransferType::Take);
    assert_eq!(calls2[1].transfer_type, ResourceTransferType::Untake);
    let rec2 = diagnostics.status()["sections"]["main_audio_recovery"].clone();
    assert_eq!(rec2["steps"]["acquire"]["step"], "take_audio");
    assert_eq!(rec2["steps"]["acquire"]["ok"], true);
    assert_eq!(rec2["steps"]["release"]["step"], "untake_audio");
    assert_eq!(rec2["steps"]["release"]["ok"], false);
    let log_text = diagnostics.export()["log"]["text"].as_str().unwrap_or("").to_string();
    assert!(log_text.contains("UntakeMainAudio MainAudio (manual)"), "{log_text}");

    // Failed take_audio on automatic hangup still attempts untake_audio and records both steps.
    let session3 = MockSession::new(1);
    let (link3, mut receiver3) = car_with_receiver(diagnostics.clone(), session3.clone());
    receiver3.on_initial_setup().await.unwrap();
    receiver3.on_record().await.unwrap();
    receiver3.on_modes(&mode_state(EntityEnum::Controller, EntityEnum::None, SpeechMode::None)).await;
    receiver3.on_modes(&mode_state(EntityEnum::None, EntityEnum::None, SpeechMode::None)).await;
    tokio::time::timeout(Duration::from_secs(1), async {
        while session3.take_calls().len() < 2 {
            session3.notify.notified().await;
        }
    })
    .await
    .expect("auto hangup untake must still run when take fails");
    wait_for_idle(&link3).await;
    let calls3 = session3.take_calls();
    assert_eq!(calls3[0].transfer_type, ResourceTransferType::Take);
    assert_eq!(calls3[1].transfer_type, ResourceTransferType::Untake);
    let rec3 = diagnostics.status()["sections"]["main_audio_recovery"].clone();
    assert_eq!(rec3["source"], "hangup");
    assert_eq!(rec3["result"], "error");
    assert_eq!(rec3["steps"]["acquire"]["ok"], false);
    assert_eq!(rec3["steps"]["release"]["ok"], true);
}

#[tokio::test(flavor = "current_thread")]
async fn phone_hangup_modes_off_borrow_take_and_hot_reload() {
    let diagnostics = Diagnostics::new();
    let session = MockSession::new(0);
    let (link, mut receiver) = car_with_receiver(diagnostics.clone(), session.clone());
    receiver.on_initial_setup().await.unwrap();
    receiver.on_record().await.unwrap();

    // 1. Off skips hangup recovery and records status.
    link.0.next_hangup_recovery.send_replace(HangupRecoveryConfig {
        mode: HangupRecoveryMode::Off,
        delay_ms: 500,
    });
    receiver.on_modes(&mode_state(EntityEnum::Controller, EntityEnum::None, SpeechMode::None)).await;
    receiver.on_modes(&mode_state(EntityEnum::None, EntityEnum::None, SpeechMode::None)).await;
    tokio::task::yield_now().await;
    assert!(session.take_calls().is_empty());
    assert!(link.0.main_audio_recovery.is_idle());
    let rec = diagnostics.status()["sections"]["main_audio_recovery"].clone();
    assert_eq!(rec["source"], "hangup");
    assert_eq!(rec["mode"], "off");
    assert_eq!(rec["delay_ms"], 500);
    assert_eq!(rec["result"], "skipped");

    // 2. Hot-reload to Take (0 ms) sends Take -> Untake immediately.
    link.0.next_hangup_recovery.send_replace(HangupRecoveryConfig {
        mode: HangupRecoveryMode::Take,
        delay_ms: 0,
    });
    receiver.on_modes(&mode_state(EntityEnum::Controller, EntityEnum::None, SpeechMode::None)).await;
    receiver.on_modes(&mode_state(EntityEnum::None, EntityEnum::None, SpeechMode::None)).await;
    tokio::time::timeout(Duration::from_secs(1), async {
        while session.take_calls().len() < 2 {
            session.notify.notified().await;
        }
    })
    .await
    .expect("Take -> Untake completed");
    wait_for_idle(&link).await;
    let calls = session.take_calls();
    assert_eq!(calls[0].transfer_type, ResourceTransferType::Take);
    assert_eq!(calls[1].transfer_type, ResourceTransferType::Untake);
    let rec = diagnostics.status()["sections"]["main_audio_recovery"].clone();
    assert_eq!(rec["source"], "hangup");
    assert_eq!(rec["mode"], "take");
    assert_eq!(rec["delay_ms"], 0);
    assert_eq!(rec["result"], "ok");
    assert_eq!(rec["main_audio"], "ControllerHas");

    // 3. Hot-reload to Borrow (25 ms) delays before sending Borrow -> Unborrow.
    link.0.next_hangup_recovery.send_replace(HangupRecoveryConfig {
        mode: HangupRecoveryMode::Borrow,
        delay_ms: 25,
    });
    receiver.on_modes(&mode_state(EntityEnum::Controller, EntityEnum::None, SpeechMode::None)).await;
    let started = std::time::Instant::now();
    receiver.on_modes(&mode_state(EntityEnum::None, EntityEnum::None, SpeechMode::None)).await;
    assert_eq!(session.take_calls().len(), 2, "Borrow must wait for delay_ms");
    tokio::time::timeout(Duration::from_secs(1), async {
        while session.take_calls().len() < 4 {
            session.notify.notified().await;
        }
    })
    .await
    .expect("Borrow -> Unborrow completed after delay");
    assert!(started.elapsed() >= Duration::from_millis(20));
    wait_for_idle(&link).await;
    let calls = session.take_calls();
    assert_eq!(calls[2].transfer_type, ResourceTransferType::Borrow);
    assert_eq!(calls[3].transfer_type, ResourceTransferType::Unborrow);
    let rec = diagnostics.status()["sections"]["main_audio_recovery"].clone();
    assert_eq!(rec["mode"], "borrow");
    assert_eq!(rec["delay_ms"], 25);
    assert_eq!(rec["result"], "ok");
}

#[tokio::test(flavor = "current_thread")]
async fn phone_hangup_wait_ignores_siri_but_cancels_on_call_without_aborting_in_flight() {
    let diagnostics = Diagnostics::new();
    let session = MockSession::new(0);
    let (link, mut receiver) = car_with_receiver(diagnostics.clone(), session.clone());
    link.0.next_hangup_recovery.send_replace(HangupRecoveryConfig {
        mode: HangupRecoveryMode::Borrow,
        delay_ms: 50,
    });
    receiver.on_initial_setup().await.unwrap();
    receiver.on_record().await.unwrap();

    // 1. Siri starting during wait does NOT cancel recovery.
    receiver.on_modes(&mode_state(EntityEnum::Controller, EntityEnum::None, SpeechMode::None)).await;
    receiver.on_modes(&mode_state(EntityEnum::None, EntityEnum::None, SpeechMode::None)).await;
    tokio::time::sleep(Duration::from_millis(15)).await;
    receiver.on_modes(&mode_state(EntityEnum::None, EntityEnum::Controller, SpeechMode::Speaking)).await;
    tokio::time::timeout(Duration::from_secs(1), async {
        while session.take_calls().len() < 2 {
            session.notify.notified().await;
        }
    })
    .await
    .expect("Siri during wait must not cancel Borrow");
    wait_for_idle(&link).await;
    assert_eq!(session.take_calls()[0].transfer_type, ResourceTransferType::Borrow);
    assert_eq!(session.take_calls()[1].transfer_type, ResourceTransferType::Unborrow);
    receiver.on_modes(&mode_state(EntityEnum::None, EntityEnum::None, SpeechMode::None)).await;

    // 2. New Controller call during wait cancels timer immediately.
    link.0.next_hangup_recovery.send_replace(HangupRecoveryConfig {
        mode: HangupRecoveryMode::Borrow,
        delay_ms: 150,
    });
    receiver.on_modes(&mode_state(EntityEnum::Controller, EntityEnum::None, SpeechMode::None)).await;
    receiver.on_modes(&mode_state(EntityEnum::None, EntityEnum::None, SpeechMode::None)).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    receiver.on_modes(&mode_state(EntityEnum::Controller, EntityEnum::None, SpeechMode::None)).await;
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert_eq!(session.take_calls().len(), 2, "New call during wait must cancel Borrow");
    assert!(link.0.main_audio_recovery.is_idle());
    let rec = diagnostics.status()["sections"]["main_audio_recovery"].clone();
    assert_eq!(rec["result"], "skipped");
    assert_eq!(rec["error"], "call active");

    // 3. In-flight Borrow -> Unborrow is NEVER aborted by new call, Siri, or release_phone.
    let phone = link.0.video_source.lock().unwrap().owner.expect("active phone owner");
    link.0.next_hangup_recovery.send_replace(HangupRecoveryConfig {
        mode: HangupRecoveryMode::Borrow,
        delay_ms: 20,
    });
    let guard = session.gate.lock().await;
    receiver.on_modes(&mode_state(EntityEnum::None, EntityEnum::None, SpeechMode::None)).await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    // Now past delay_ms: recovery is in flight waiting on session.gate.
    receiver.on_modes(&mode_state(EntityEnum::Controller, EntityEnum::Controller, SpeechMode::Speaking)).await;
    link.release_phone(phone);
    drop(guard);
    tokio::time::timeout(Duration::from_secs(1), async {
        while session.take_calls().len() < 4 {
            session.notify.notified().await;
        }
    })
    .await
    .expect("in-flight Borrow -> Unborrow must finish despite call/Siri/release_phone");
    wait_for_idle(&link).await;
    let calls = session.take_calls();
    assert_eq!(calls[2].transfer_type, ResourceTransferType::Borrow);
    assert_eq!(calls[3].transfer_type, ResourceTransferType::Unborrow);
    let rec = diagnostics.status()["sections"]["main_audio_recovery"].clone();
    assert_eq!(rec["result"], "ok");
    assert_eq!(rec["source"], "hangup");
}

#[tokio::test(flavor = "current_thread")]
async fn manual_recovery_http_disconnect_unblocks_diagnostic_loop_while_background_completes() {
    let diagnostics = Diagnostics::new();
    let monitor = Monitor::new(diagnostics.clone());
    let session = MockSession::new(0);
    let (link, mut receiver) = car_with_receiver(diagnostics.clone(), session.clone());
    receiver.on_initial_setup().await.unwrap();
    receiver.on_record().await.unwrap();

    let (actions_tx, actions_rx) = tokio::sync::mpsc::channel(4);
    let worker = tokio::spawn(link.clone().diagnostics(actions_rx, monitor));

    let guard = session.gate.lock().await;
    let (tx1, rx1) = tokio::sync::oneshot::channel();
    actions_tx
        .send(crate::web::DiagnosticAction::RecoverMainAudio {
            mode: MainAudioRecoveryAction::Borrow,
            reply: tx1,
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    drop(rx1);
    tokio::time::sleep(Duration::from_millis(20)).await;

    let (tx2, rx2) = tokio::sync::oneshot::channel();
    actions_tx
        .send(crate::web::DiagnosticAction::RecoverMainAudio {
            mode: MainAudioRecoveryAction::Take,
            reply: tx2,
        })
        .await
        .unwrap();
    let err = tokio::time::timeout(Duration::from_millis(200), rx2)
        .await
        .expect("diagnostic loop unblocked promptly after HTTP disconnect")
        .unwrap()
        .unwrap_err();
    assert!(err.to_string().contains("已有 CarPlay 主音频恢复正在运行"), "{err}");

    drop(guard);
    tokio::time::timeout(Duration::from_secs(1), async {
        while session.take_calls().len() < 2 {
            session.notify.notified().await;
        }
    })
    .await
    .expect("background borrow/unborrow completed after HTTP disconnect");
    wait_for_idle(&link).await;
    let calls = session.take_calls();
    assert_eq!(calls[0].transfer_type, ResourceTransferType::Borrow);
    assert_eq!(calls[1].transfer_type, ResourceTransferType::Unborrow);

    drop(actions_tx);
    worker.await.unwrap().unwrap();
}
