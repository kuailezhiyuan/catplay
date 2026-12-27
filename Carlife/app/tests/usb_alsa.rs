use super::*;
use crate::{
    audio::{Role, audio_proxy::Player},
    config::Config,
    diagnostics::Diagnostics,
    monitor::Monitor,
    proxy_rpc::{
        car_manager::CarManager,
        rx_bridge::{apply_media_sample_rate, configure_info},
    },
};
use catplay_carplay::{
    audio::{AudioPlayer, AudioPlayerEvent, AudioStreamBasicDescription, RingBuffer},
    msg::{AudioFormat, AudioType, InfoMessageResponse, StreamType},
};
use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

struct MockState {
    hw_rate: u32,
    probed_rate: Option<u32>,
    open_calls: usize,
    fail_opens: usize,
    written: Vec<i16>,
    drains: usize,
    drops: usize,
    xrun_once: bool,
    disconnect_once: bool,
    active_streams: usize,
}

impl MockState {
    fn new(hw_rate: u32) -> Self {
        Self {
            hw_rate,
            probed_rate: Some(hw_rate),
            open_calls: 0,
            fail_opens: 0,
            written: Vec::new(),
            drains: 0,
            drops: 0,
            xrun_once: false,
            disconnect_once: false,
            active_streams: 0,
        }
    }
}

struct MockStream {
    state: Arc<Mutex<MockState>>,
    hw_rate: u32,
    write_delay: Duration,
    drained: bool,
}

impl Drop for MockStream {
    fn drop(&mut self) {
        let mut s = self.state.lock().unwrap();
        s.active_streams = s.active_streams.saturating_sub(1);
    }
}

impl AlsaStream for MockStream {
    fn device_name(&self) -> &str {
        "hw:mock,0"
    }
    fn sample_rate(&self) -> u32 {
        self.hw_rate
    }
    fn write_frames(&mut self, interleaved_s16: &[i16]) -> Result<WriteOutcome, AlsaWriteError> {
        if !self.write_delay.is_zero() {
            thread::sleep(self.write_delay);
        }
        if self.drained {
            return Err(AlsaWriteError::Disconnected("mock EBADFD".into()));
        }
        let mut s = self.state.lock().unwrap();
        if s.disconnect_once {
            s.disconnect_once = false;
            return Err(AlsaWriteError::Disconnected("mock ENODEV".into()));
        }
        let xruns = if s.xrun_once {
            s.xrun_once = false;
            1
        } else {
            0
        };
        s.written.extend_from_slice(interleaved_s16);
        Ok(WriteOutcome {
            frames_written: (interleaved_s16.len() / 2) as u64,
            xruns,
        })
    }
    fn drain(&mut self) {
        self.drained = true;
        self.state.lock().unwrap().drains += 1;
    }
    fn drop_pcm(&mut self) {
        self.state.lock().unwrap().drops += 1;
    }
}

struct MockBackend {
    state: Arc<Mutex<MockState>>,
    write_delay: Duration,
}

impl AlsaBackend for MockBackend {
    fn probe_rate(&self) -> Option<u32> {
        self.state.lock().unwrap().probed_rate
    }
    fn open(&self, _requested_rate: u32) -> Result<Box<dyn AlsaStream>, String> {
        let mut s = self.state.lock().unwrap();
        s.open_calls += 1;
        if s.fail_opens > 0 {
            s.fail_opens -= 1;
            return Err("mock open busy".into());
        }
        s.active_streams += 1;
        Ok(Box::new(MockStream {
            state: self.state.clone(),
            hw_rate: s.hw_rate,
            write_delay: self.write_delay,
            drained: false,
        }))
    }
}

fn to_le_bytes(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

fn wait_until(pred: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if pred() {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("condition not met before timeout");
}

#[test]
fn choose_preferred_rate_matches_civic_fixed_44k_and_flexible_dacs() {
    assert_eq!(choose_preferred_rate(0, 0), None);
    assert_eq!(choose_preferred_rate(44_100, 44_100), Some(44_100));
    assert_eq!(choose_preferred_rate(32_000, 44_100), Some(44_100));
    assert_eq!(choose_preferred_rate(44_100, 48_000), Some(48_000));
    assert_eq!(choose_preferred_rate(16_000, 32_000), Some(32_000));
}

#[test]
fn direct_44100_stereo_passthrough_preserves_exact_samples() {
    let state = Arc::new(Mutex::new(MockState::new(44_100)));
    let backend = Arc::new(MockBackend {
        state: state.clone(),
        write_delay: Duration::ZERO,
    });
    let media = UsbAlsaMedia::start_with_backend(backend);
    media.set_format(PcmFormat {
        sample_rate: 44_100,
        channels: 2,
        sample_bits: 16,
    });
    let s1: Vec<i16> = (0..1024).map(|i| (i * 13 - 2000) as i16).collect();
    let s2: Vec<i16> = (1024..2048).map(|i| (i * 7 - 5000) as i16).collect();
    media.push_pcm(to_le_bytes(&s1));
    media.push_pcm(to_le_bytes(&s2));
    media.ended();

    wait_until(|| state.lock().unwrap().written.len() == 2048);
    wait_until(|| state.lock().unwrap().drains == 1 && state.lock().unwrap().active_streams == 0);
    let expected: Vec<i16> = s1.into_iter().chain(s2).collect();
    assert_eq!(state.lock().unwrap().written, expected);
    assert_eq!(media.status_json()["frames_written"], 1024);
    assert_eq!(media.status_json()["hw_rate"], 44_100);
    assert_eq!(media.status_json()["active"], false);
    media.shutdown();
}

#[test]
fn downsamples_48k_and_upmixes_mono_to_44100_stereo() {
    let state = Arc::new(Mutex::new(MockState::new(44_100)));
    let backend = Arc::new(MockBackend {
        state: state.clone(),
        write_delay: Duration::ZERO,
    });
    let media = UsbAlsaMedia::start_with_backend(backend);
    media.set_format(PcmFormat {
        sample_rate: 48_000,
        channels: 1,
        sample_bits: 16,
    });
    let mono: Vec<i16> = (0..480).map(|i| ((i % 48) * 300) as i16).collect();
    media.push_pcm(to_le_bytes(&mono));
    media.ended();

    wait_until(|| state.lock().unwrap().drains == 1);
    let written = state.lock().unwrap().written.clone();
    let frames = written.len() / 2;
    assert!(
        (430..=450).contains(&frames),
        "expected ~441 stereo frames from 480 mono 48kHz frames, got {frames}"
    );
    for pair in written.chunks_exact(2) {
        assert_eq!(pair[0], pair[1]);
    }
    media.shutdown();
}

#[test]
fn recovers_from_xrun_disconnect_and_open_failures() {
    let state = Arc::new(Mutex::new(MockState::new(44_100)));
    {
        let mut s = state.lock().unwrap();
        s.fail_opens = 1;
        s.disconnect_once = true;
        s.xrun_once = true;
    }
    let backend = Arc::new(MockBackend {
        state: state.clone(),
        write_delay: Duration::ZERO,
    });
    let media = UsbAlsaMedia::start_with_backend(backend);
    media.set_format(PcmFormat {
        sample_rate: 44_100,
        channels: 2,
        sample_bits: 16,
    });
    // Retry gating is packet-count driven (OPEN_RETRY_PACKETS = 16); feed packets
    // without overrunning MAX_QUEUED_PACKETS until fail_open + disconnect + xrun recover.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut seq = 0i16;
    while state.lock().unwrap().written.len() < 400 && Instant::now() < deadline {
        media.push_pcm(to_le_bytes(&[seq.wrapping_add(100); 200]));
        seq = seq.wrapping_add(1);
        thread::sleep(Duration::from_millis(1));
    }

    wait_until(|| state.lock().unwrap().written.len() >= 400);
    let status = media.status_json();
    assert_eq!(status["xruns"], 1);
    assert!(status["reopens"].as_u64().unwrap() >= 1);
    assert!(status["last_error"].is_null());
    assert!(state.lock().unwrap().open_calls >= 3);
    media.shutdown();
}

#[test]
fn bounds_overruns_without_blocking_producer() {
    let state = Arc::new(Mutex::new(MockState::new(44_100)));
    let backend = Arc::new(MockBackend {
        state: state.clone(),
        write_delay: Duration::from_millis(8),
    });
    let media = UsbAlsaMedia::start_with_backend(backend);
    media.set_format(PcmFormat {
        sample_rate: 44_100,
        channels: 2,
        sample_bits: 16,
    });
    let started = Instant::now();
    for i in 0..64i16 {
        media.push_pcm(to_le_bytes(&[i; 64]));
    }
    assert!(started.elapsed() < Duration::from_millis(100));
    let status = media.status_json();
    assert!(status["overruns"].as_u64().unwrap() > 0);
    assert!(status["dropped_packets"].as_u64().unwrap() > 0);
    media.shutdown();
}

#[test]
fn pause_drains_and_closes_idle_while_discard_drops_immediately() {
    let state = Arc::new(Mutex::new(MockState::new(44_100)));
    let backend = Arc::new(MockBackend {
        state: state.clone(),
        write_delay: Duration::ZERO,
    });
    let media = UsbAlsaMedia::start_with_backend(backend);
    media.push_pcm(to_le_bytes(&[10; 128]));
    media.pause();
    wait_until(|| state.lock().unwrap().drains == 1 && state.lock().unwrap().active_streams == 0);
    assert_eq!(state.lock().unwrap().written.len(), 128);

    media.push_pcm(to_le_bytes(&[20; 128]));
    media.push_pcm(to_le_bytes(&[30; 128]));
    wait_until(|| state.lock().unwrap().active_streams == 1 && state.lock().unwrap().written.len() == 384);
    assert_eq!(state.lock().unwrap().open_calls, 2);
    media.discard();
    wait_until(|| state.lock().unwrap().active_streams == 0);
    assert!(state.lock().unwrap().drops >= 1);
    media.shutdown();
}

#[test]
fn native_mode_routes_media_to_alsa_and_keeps_aoa_on_openlife_sink() {
    let make_player = |link: &CarManager, phone: u64, id: u64| {
        let format = AudioStreamBasicDescription::fill_pcm(44_100, 16, 16, 2, false);
        let (mut producer, consumer) = RingBuffer::spsc(8192);
        let mut player = Player::new(
            link.clone(),
            phone,
            id,
            Role::Media,
            format,
            Monitor::new(Diagnostics::new()),
        );
        player.init(consumer, format).unwrap();
        let samples = vec![77i16; 2048];
        let _ = producer.write(&samples);
        player.on_event(AudioPlayerEvent::Start);
        player.on_event(AudioPlayerEvent::Pause);
        player.on_event(AudioPlayerEvent::Stop);
        samples
    };

    // Native USB mode: ALSA receives PCM, OpenLife media outlet stays empty.
    let alsa_state = Arc::new(Mutex::new(MockState::new(44_100)));
    let media = UsbAlsaMedia::start_with_backend(Arc::new(MockBackend {
        state: alsa_state.clone(),
        write_delay: Duration::ZERO,
    }));
    let native_link = CarManager::new(Config::default());
    let native_outlet = native_link.0.outlet.take_media().unwrap();
    native_link.0.ready.store(true, Ordering::Release);
    native_link.set_usb_alsa_media(media.clone());
    native_link.record_phone(1);
    let expected = make_player(&native_link, 1, 1);
    wait_until(|| alsa_state.lock().unwrap().written.len() == expected.len());
    assert_eq!(alsa_state.lock().unwrap().written, expected);
    assert!(native_outlet.is_empty());
    assert_eq!(native_link.preferred_media_sample_rate(), Some(44_100));
    media.shutdown();

    // Android AOA mode: OpenLife outlet still receives Media::Format / Pcm / Ended.
    let aoa_link = CarManager::new(Config::default());
    let mut aoa_outlet = aoa_link.0.outlet.take_media().unwrap();
    aoa_link.0.ready.store(true, Ordering::Release);
    aoa_link.record_phone(2);
    let _ = make_player(&aoa_link, 2, 1);
    assert!(!aoa_outlet.is_empty());
    assert!(aoa_outlet.try_recv().is_ok());
    assert_eq!(aoa_link.preferred_media_sample_rate(), None);
}

#[test]
fn apply_media_sample_rate_only_constrains_media_when_sink_is_44100() {
    let config = Config::default();
    let media_formats = |preferred: Option<u32>| {
        let mut info = InfoMessageResponse::default();
        configure_info(&mut info, &config, None);
        apply_media_sample_rate(&mut info, preferred);
        let main = info
            .audio_formats
            .iter()
            .find(|f| f.stream_type == StreamType::MainAudio && f.audio_type == Some(AudioType::Media))
            .and_then(|f| f.audio_output_formats);
        let high = info
            .audio_formats
            .iter()
            .find(|f| f.stream_type == StreamType::MainHighAudio && f.audio_type == Some(AudioType::Media))
            .and_then(|f| f.audio_output_formats);
        let alert = info
            .audio_formats
            .iter()
            .find(|f| f.stream_type == StreamType::MainAudio && f.audio_type == Some(AudioType::Alert))
            .and_then(|f| f.audio_output_formats);
        (main, high, alert)
    };

    let (main44, high44, alert44) = media_formats(Some(44_100));
    assert_eq!(main44, Some(AudioFormat::PCM_44100_STEREO));
    assert_eq!(high44, Some(AudioFormat::AAC_LC_44100_STEREO));

    let (main48, high48, alert48) = media_formats(Some(48_000));
    let (main_none, high_none, alert_none) = media_formats(None);
    assert_eq!(main48, main_none);
    assert_eq!(high48, high_none);
    assert_eq!(high48, Some(AudioFormat::AAC_LC_48000_STEREO));
    assert_eq!(alert44, alert48);
    assert_eq!(alert44, alert_none);
}

#[test]
fn playing_change_callback_toggles_across_push_pause_resume_discard() {
    let state = Arc::new(Mutex::new(MockState::new(44_100)));
    let backend = Arc::new(MockBackend {
        state: state.clone(),
        write_delay: Duration::ZERO,
    });
    let events = Arc::new(Mutex::new(Vec::<bool>::new()));
    let events_cb = events.clone();
    let media = UsbAlsaMedia::start_with_backend_and_callback(
        backend,
        Some(Arc::new(move |playing| {
            events_cb.lock().unwrap().push(playing);
        })),
    );

    media.set_format(PcmFormat {
        sample_rate: 44_100,
        channels: 2,
        sample_bits: 16,
    });
    media.push_pcm(to_le_bytes(&[42; 256]));
    media.push_pcm(to_le_bytes(&[43; 256]));
    wait_until(|| *events.lock().unwrap() == [true]);
    media.pause();
    wait_until(|| *events.lock().unwrap() == [true, false]);
    wait_until(|| state.lock().unwrap().active_streams == 0);

    media.push_pcm(to_le_bytes(&[44; 256]));
    media.push_pcm(to_le_bytes(&[45; 256]));
    wait_until(|| *events.lock().unwrap() == [true, false, true]);
    media.discard();
    wait_until(|| *events.lock().unwrap() == [true, false, true, false]);
    wait_until(|| state.lock().unwrap().active_streams == 0);
    media.shutdown();
}

#[test]
fn media_retire_drains_via_ended_without_discard() {
    let state = Arc::new(Mutex::new(MockState::new(44_100)));
    let media = UsbAlsaMedia::start_with_backend(Arc::new(MockBackend {
        state: state.clone(),
        write_delay: Duration::ZERO,
    }));
    let link = CarManager::new(Config::default());
    let _outlet = link.0.outlet.take_media().unwrap();
    link.0.ready.store(true, Ordering::Release);
    link.set_usb_alsa_media(media.clone());
    link.record_phone(1);

    let format = AudioStreamBasicDescription::fill_pcm(44_100, 16, 16, 2, false);
    let (mut producer, consumer) = RingBuffer::spsc(8192);
    let mut player = Player::new(link.clone(), 1, 1, Role::Media, format, Monitor::new(Diagnostics::new()));
    player.init(consumer, format).unwrap();
    let samples = vec![55i16; 2048];
    let _ = producer.write(&samples);
    player.on_event(AudioPlayerEvent::Start);
    wait_until(|| state.lock().unwrap().written.len() == samples.len());

    // Replacing phone invokes Media::retire(), which must drain via media_ended() instead of discard().
    link.switch_phone_audio(Some(2));
    wait_until(|| state.lock().unwrap().drains == 1 && state.lock().unwrap().active_streams == 0);
    assert_eq!(state.lock().unwrap().drops, 0);
    assert_eq!(state.lock().unwrap().written, samples);
    media.shutdown();
}

#[tokio::test]
async fn native_host_ignores_carlife_media_keys_and_forwards_iap2_keys_before_idr() {
    use crate::carlife_output::session::Host;
    use catplay_carplay::{
        carplay_rx::sink::{AirPlayReceiverHandleImpl, AirPlayServerShared},
        clock::TimingClient,
        msg::Command as AirPlayCommand,
        rtsp_frame::{HttpStatus, RtspQueue, RtspResponse},
    };
    use catplay_util::mpsc as q;
    use openlife_md::{Command as PanelCommand, Contact, PanelInput, TouchEvent, TouchPhase, link::Input};

    let (events, mut drain) = RtspQueue::fifo();
    let handle = AirPlayReceiverHandleImpl::new(
        Some(events.clone()),
        TimingClient::new().1,
        q::unbounded().0,
        "wlan0",
        true,
        q::channel(1).0,
    );
    let shared = AirPlayServerShared::new();
    let _guard = shared.lock(Arc::new(handle)).unwrap();
    struct NoopAlsa;
    impl AlsaBackend for NoopAlsa {
        fn probe_rate(&self) -> Option<u32> {
            None
        }
        fn open(&self, _requested_rate: u32) -> Result<Box<dyn AlsaStream>, String> {
            Err("unused".into())
        }
    }
    let link = CarManager::new(Config::default());
    link.set_usb_alsa_media(UsbAlsaMedia::start_with_backend(Arc::new(NoopAlsa)));
    let monitor = Monitor::new(Diagnostics::new());
    let input_task = link.0.input.spawn(monitor.clone());
    let host = Host {
        native_usb: true,
        link: link.clone(),
        shared: shared.clone(),
        monitor,
    };

    // Owner is set, but no video IDR has arrived (phone_ready() == false).
    link.record_phone(1);
    for cmd in [
        PanelCommand::Play,
        PanelCommand::Pause,
        PanelCommand::PlayPause,
        PanelCommand::Next,
        PanelCommand::Prev,
    ] {
        host.panel_input(PanelInput::Command(cmd)).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(events.outgoing_size(), 0);

    // iAP2 media key still reaches iPhone before video IDR as long as owner is set.
    link.route_iap2_media_key(&shared, PanelCommand::Play);
    link.route_iap2_media_key(&shared, PanelCommand::Next);
    for expected in [vec![1u8], vec![0u8], vec![4u8], vec![0u8]] {
        tokio::time::timeout(Duration::from_secs(1), async {
            while events.outgoing_size() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let reqs = drain.drain();
        assert_eq!(reqs.len(), 1);
        let AirPlayCommand::HidSendReport(hid) = AirPlayCommand::deserialize(&reqs[0].payload).unwrap() else {
            panic!("expected HidSendReport");
        };
        assert_eq!(hid.hid_report.as_ref(), expected.as_slice());
        drain.feed(RtspResponse::new(None, HttpStatus::Ok));
    }

    // Even once video is ready, CarLife Ch6 media keys remain ignored while Home, Siri, and Touch work.
    let _video_outlet = link.0.outlet.take_video().unwrap();
    link.0.video_enabled.store(true, Ordering::Release);
    link.phone_screen_started(1, 1);
    link.phone_video(1, 1, bytes::Bytes::from_static(&[0, 0, 0, 1, 0x65]), 0, true);
    host.panel_input(PanelInput::Command(PanelCommand::Next)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(events.outgoing_size(), 0);

    host.panel_input(PanelInput::Command(PanelCommand::Home)).await.unwrap();
    for expected in [vec![2u8, 0, 0, 0], vec![0u8, 0, 0, 0]] {
        tokio::time::timeout(Duration::from_secs(1), async {
            while events.outgoing_size() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let reqs = drain.drain();
        assert_eq!(reqs.len(), 1);
        let AirPlayCommand::HidSendReport(hid) = AirPlayCommand::deserialize(&reqs[0].payload).unwrap() else {
            panic!("expected HidSendReport for Home");
        };
        assert_eq!(hid.hid_report.as_ref(), expected.as_slice());
        drain.feed(RtspResponse::new(None, HttpStatus::Ok));
    }

    host.panel_input(PanelInput::VoiceKey(true)).await.unwrap();
    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(1), async {
            while events.outgoing_size() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let reqs = drain.drain();
        assert_eq!(reqs.len(), 1);
        assert!(matches!(
            AirPlayCommand::deserialize(&reqs[0].payload).unwrap(),
            AirPlayCommand::RequestSiri(_)
        ));
        drain.feed(RtspResponse::new(None, HttpStatus::Ok));
    }

    host.panel_input(PanelInput::Touch(TouchEvent::default())).await.unwrap();
    link.route_input(
        &shared,
        crate::proxy_rpc::car_to_iphone::Event::Touch(vec![Contact {
            id: 0,
            x: 100,
            y: 120,
            phase: TouchPhase::Down,
        }]),
    );
    tokio::time::timeout(Duration::from_secs(1), async {
        while events.outgoing_size() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let reqs = drain.drain();
    assert_eq!(reqs.len(), 1);
    assert!(matches!(
        AirPlayCommand::deserialize(&reqs[0].payload).unwrap(),
        AirPlayCommand::HidSendReport(_)
    ));
    drain.feed(RtspResponse::new(None, HttpStatus::Ok));

    link.0.input.retire();
    input_task.abort();
}

#[test]
fn native_now_playing_merges_deltas_resets_pid_and_overrides_when_alsa_active() {
    use crate::carlife_output::native_bridge::NativePlaybackStatus;
    use crate::proxy_rpc::metadata::NativeNowPlayingState;
    use catplay_csm::msg::{NowPlayingUpdate, NowPlayingUpdateMediaItemAttributes, NowPlayingUpdatePlaybackAttributes, PlaybackStatus};

    let mut state = NativeNowPlayingState::default();

    let first = state
        .update_from_csm(&NowPlayingUpdate {
            media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                media_item_persistent_identifier: Some(10),
                media_item_title: Some("Song A".into()),
                media_item_artist: Some("Artist A".into()),
                media_item_album_title: Some("Album A".into()),
                media_item_playback_duration_in_milliseconds: Some(200_000),
                ..Default::default()
            }),
            playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                playback_status: Some(PlaybackStatus::Paused),
                playback_elapsed_time_in_milliseconds: Some(10_000),
                playback_app_name: Some("Music".into()),
                playback_app_bundle_id: Some("com.apple.Music".into()),
                playback_speed: Some(0),
                ..Default::default()
            }),
        })
        .unwrap();
    assert_eq!(first.title.as_deref(), Some("Song A"));
    assert_eq!(first.playback_status, NativePlaybackStatus::Paused);
    assert_eq!(first.playback_speed, 0);

    // Exact duplicate snapshot is suppressed.
    assert!(
        state
            .update_from_csm(&NowPlayingUpdate {
                media_item_attributes: None,
                playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                    playback_elapsed_time_in_milliseconds: Some(10_000),
                    ..Default::default()
                }),
            })
            .is_none()
    );
    // Any changed snapshot (including elapsed_ms) publishes immediately with no throttle timer.
    let ticked = state
        .update_from_csm(&NowPlayingUpdate {
            media_item_attributes: None,
            playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                playback_elapsed_time_in_milliseconds: Some(11_200),
                ..Default::default()
            }),
        })
        .unwrap();
    assert_eq!(ticked.elapsed_ms, Some(11_200));

    // New PID clears stale album/artist/duration/elapsed.
    let next_track = state
        .update_from_csm(&NowPlayingUpdate {
            media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                media_item_persistent_identifier: Some(11),
                media_item_title: Some("Song B".into()),
                ..Default::default()
            }),
            playback_attributes: None,
        })
        .unwrap();
    assert_eq!(next_track.title.as_deref(), Some("Song B"));
    assert_eq!(next_track.artist, None);
    assert_eq!(next_track.album, None);
    assert_eq!(next_track.duration_ms, None);
    assert_eq!(next_track.elapsed_ms, None);

    // ALSA active overrides status/speed even if phone reported Paused.
    let active = state.set_alsa_playing(true).unwrap();
    assert_eq!(active.playback_status, NativePlaybackStatus::Playing);
    assert_eq!(active.playback_speed, 100);
    assert!(active.alsa_active);

    // Phone disconnect clears metadata; empty title falls back to "CarPlay" while ALSA is active.
    let cleared = state.clear_phone().unwrap();
    assert_eq!(cleared.title.as_deref(), Some("CarPlay"));
    assert_eq!(cleared.app_name.as_deref(), Some("CarPlay"));
    assert_eq!(cleared.pid, Some(1));
    assert_eq!(cleared.playback_status, NativePlaybackStatus::Playing);

    let stopped = state.set_alsa_playing(false).unwrap();
    assert_eq!(stopped.playback_status, NativePlaybackStatus::Stopped);
    assert_eq!(stopped.playback_speed, 0);
    assert!(!stopped.alsa_active);
}

#[tokio::test]
async fn native_bridge_reports_record_release_and_playing_on_reattach() {
    use crate::carlife_output::native_bridge::AppToProbe;
    use catplay_csm::msg::{NowPlayingUpdate, NowPlayingUpdatePlaybackAttributes, PlaybackStatus};
    use tokio::sync::mpsc;

    let link = CarManager::new(Config::default());
    let actor = link.spawn_native_actor_at(std::env::temp_dir().join("unused-startup-play.jpg"));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let guard = link.attach_native_bridge(tx);
    assert!(matches!(rx.recv().await, Some(AppToProbe::MediaOptions { .. })));
    assert!(matches!(rx.recv().await, Some(AppToProbe::NowPlaying(_))));
    link.record_phone(1);
    assert_eq!(
        rx.recv().await,
        Some(AppToProbe::PhoneSession {
            ready: true,
            playing: false
        })
    );
    link.release_phone(1);
    assert_eq!(
        rx.recv().await,
        Some(AppToProbe::PhoneSession {
            ready: false,
            playing: false
        })
    );
    drop(guard);

    // A phone may already be playing before the first ALSA write.
    link.update_native_now_playing(&NowPlayingUpdate {
        playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
            playback_status: Some(PlaybackStatus::Playing),
            ..Default::default()
        }),
        ..Default::default()
    });
    link.record_phone(2);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let _guard = link.attach_native_bridge(tx);
    assert!(matches!(rx.recv().await, Some(AppToProbe::MediaOptions { .. })));
    assert!(matches!(rx.recv().await, Some(AppToProbe::NowPlaying(_))));
    assert_eq!(
        rx.recv().await,
        Some(AppToProbe::PhoneSession {
            ready: true,
            playing: true
        })
    );
    actor.abort();
}
