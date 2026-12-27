//! Binds incoming iPhones to one OpenLife head unit session.
use super::{car_to_iphone::Input, metadata::Metadata};
use crate::{AppResult, config::Config, monitor::Monitor, web::DiagnosticAction};
use crate::{audio::AudioArbiter, carlife_output::session::Host};
use crate::{
    connection_ui::{ConnectionUi, UiState, VideoSource, state_label},
    pairing::Pairing,
};
use catplay_carplay::{carplay_rx::sink::AirPlayServerShared, rtsp_frame::RtspError};
use openlife_md::{
    HostCommand, SessionHandle,
    outlet::{Outlet, Sink},
};
use serde_json::json;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};

pub(crate) struct Inner {
    diagnostics: std::sync::OnceLock<Arc<crate::diagnostics::Diagnostics>>,
    pub(crate) trace: openlife_trace::Diagnostics,
    arbiter: AudioArbiter,
    config: Config,
    pub(crate) next_call: watch::Sender<crate::config::TelephonyMode>,
    pub(crate) next_hangup_recovery: watch::Sender<crate::config::HangupRecoveryConfig>,
    pub(crate) next_native_media: watch::Sender<crate::config::NativeMediaConfig>,
    renderer: Option<crate::connection_ui::RenderFrame>,
    pub(crate) outlet: Arc<Outlet>,
    pub(super) sink: Arc<Sink>,
    pub(crate) session: Mutex<Option<SessionHandle>>,
    control: Mutex<Option<(Control, catplay_util::AbortOnDropHandle<()>)>>,
    pub(super) idr_requested: AtomicBool,
    start: Instant,
    pub(crate) ready: AtomicBool,
    pub(crate) video_ready: AtomicBool,
    pub(crate) video_enabled: AtomicBool,
    pub(super) video_frames: AtomicU64,
    pub(super) video_bytes: AtomicU64,
    pub(super) video_rejected: AtomicU64,
    pub(super) video_source: Mutex<VideoSource>,
    pub(crate) input: Input,
    pub(super) pairing: Pairing,
    pub(crate) diagnostic_navigation_until_ms: AtomicU64,
    pub(crate) tbt_subscribed: AtomicBool,
    assistant_mode: std::sync::atomic::AtomicU8,
    channel: Mutex<ChannelState>,
    pub(super) metadata: Mutex<Metadata>,
    pub(crate) main_audio_recovery: super::main_audio_recovery::MainAudioRecovery,
    pub(crate) usb_alsa_media: std::sync::OnceLock<Arc<crate::audio::usb_alsa::UsbAlsaMedia>>,
    native_events: std::sync::OnceLock<mpsc::UnboundedSender<NativeEvent>>,
}

const CARLIFE_CHANNEL_FILE: &str = "carlife-channel";
const CARLIFE_CHANNEL_LIMIT: usize = 64;

#[derive(Default)]
struct ChannelState {
    current: Option<String>,
    cached: Option<String>,
}

fn normalize_channel(raw: Option<&str>) -> Option<String> {
    let text = raw?.trim();
    if text.is_empty() || text.len() > CARLIFE_CHANNEL_LIMIT {
        return None;
    }
    if text.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        Some(text.to_owned())
    } else {
        None
    }
}

fn channel_cache_path(config: &Config) -> Option<(std::path::PathBuf, bool)> {
    // Avoid cross-test pollution on the shared default `/tmp/p2l` placeholder.
    if config.persist_dir == std::path::Path::new("/tmp/p2l") {
        return None;
    }
    let ram_only = config.persist_dir.starts_with("/tmp");
    Some((config.persist_dir.join(CARLIFE_CHANNEL_FILE), ram_only))
}

fn load_cached_channel(config: &Config) -> Option<String> {
    let (path, ram_only) = channel_cache_path(config)?;
    match lycarplay_config::storage::read_if_exists(&path, ram_only, CARLIFE_CHANNEL_LIMIT) {
        Ok(Some(bytes)) => {
            let text = std::str::from_utf8(&bytes).ok();
            let normalized = normalize_channel(text);
            if normalized.is_none() {
                log::warn!("ignoring invalid cached CarLife channel in {}", path.display());
            }
            normalized
        }
        Ok(None) => None,
        Err(error) => {
            log::debug!("no cached CarLife channel at {}: {error}", path.display());
            None
        }
    }
}

fn save_cached_channel(config: &Config, channel: &str) {
    let Some((path, ram_only)) = channel_cache_path(config) else {
        return;
    };
    if let Err(error) = lycarplay_config::storage::atomic_write_if_changed(&path, channel.as_bytes(), ram_only) {
        log::warn!("persist CarLife channel to {}: {error}", path.display());
    }
}

enum NativeEvent {
    AttachBridge(mpsc::UnboundedSender<crate::carlife_output::native_bridge::AppToProbe>),
    DetachBridge,
    PhoneSession(bool),
    PhoneNowPlaying(Box<catplay_csm::msg::NowPlayingUpdate>),
    PhoneArtwork(Option<Vec<u8>>),
    PhoneCleared,
    AlsaPlaying(bool),
}

fn write_artwork_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(bytes)?;
    file.flush()?;
    drop(file);
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn remove_artwork(path: &std::path::Path) {
    if let Err(err) = std::fs::remove_file(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("remove native artwork {}: {err}", path.display());
    }
}

async fn run_native_now_playing_actor(
    rx: mpsc::UnboundedReceiver<NativeEvent>,
    options: watch::Receiver<crate::config::NativeMediaConfig>,
) {
    use crate::carlife_output::native_bridge::NATIVE_ARTWORK_PATH;
    run_native_now_playing_actor_at(rx, options, std::path::PathBuf::from(NATIVE_ARTWORK_PATH)).await;
}

async fn run_native_now_playing_actor_at(
    mut rx: mpsc::UnboundedReceiver<NativeEvent>,
    mut options: watch::Receiver<crate::config::NativeMediaConfig>,
    artwork_path: std::path::PathBuf,
) {
    use crate::carlife_output::native_bridge::{AppToProbe, MAX_ARTWORK_BYTES};

    let artwork_path_str = artwork_path.to_string_lossy().into_owned();
    let mut current_opts = *options.borrow_and_update();
    let mut state = super::metadata::NativeNowPlayingState::with_filter_credits(current_opts.lyric_filter_credits);
    let mut bridge_tx: Option<mpsc::UnboundedSender<AppToProbe>> = None;
    let mut phone_ready = false;
    let mut artwork_seq: u64 = 0;
    let mut has_artwork = false;

    loop {
        tokio::select! {
            changed = options.changed() => {
                if changed.is_err() {
                    break;
                }
                let next = *options.borrow_and_update();
                let filter_changed = next.lyric_filter_credits != current_opts.lyric_filter_credits;
                let probe_opts_changed = next.artwork_enabled != current_opts.artwork_enabled
                    || next.lyric_marquee != current_opts.lyric_marquee
                    || next.lyric_marquee_width != current_opts.lyric_marquee_width;
                current_opts = next;
                if filter_changed
                    && let Some(snapshot) = state.set_filter_credits(current_opts.lyric_filter_credits)
                    && let Some(tx) = bridge_tx.as_ref()
                    && tx.send(AppToProbe::NowPlaying(snapshot)).is_err()
                {
                    bridge_tx = None;
                }
                if probe_opts_changed
                    && let Some(tx) = bridge_tx.as_ref()
                    && tx
                        .send(AppToProbe::MediaOptions {
                            artwork_enabled: current_opts.artwork_enabled,
                            lyric_marquee: current_opts.lyric_marquee,
                            lyric_marquee_width: current_opts.lyric_marquee_width,
                        })
                        .is_err()
                {
                    bridge_tx = None;
                }
            }
            event = rx.recv() => {
                let Some(event) = event else { break };
                match event {
                    NativeEvent::AttachBridge(tx) => {
                        let initial = [
                            Some(AppToProbe::MediaOptions {
                                artwork_enabled: current_opts.artwork_enabled,
                                lyric_marquee: current_opts.lyric_marquee,
                                lyric_marquee_width: current_opts.lyric_marquee_width,
                            }),
                            Some(AppToProbe::NowPlaying(state.snapshot())),
                            phone_ready.then_some(AppToProbe::PhoneSession { ready: true, playing: state.playing() }),
                            has_artwork.then(|| AppToProbe::Artwork {
                                seq: artwork_seq,
                                path: Some(artwork_path_str.clone()),
                            }),
                        ];
                        match initial.into_iter().flatten().try_for_each(|msg| tx.send(msg)) {
                            Ok(()) => bridge_tx = Some(tx),
                            Err(error) => {
                                log::warn!("send initial iAP2 bridge state: {error}");
                                bridge_tx = None;
                            }
                        }
                    }
                    NativeEvent::PhoneSession(ready) => {
                        phone_ready = ready;
                        if let Some(tx) = bridge_tx.as_ref()
                            && let Err(error) = tx.send(AppToProbe::PhoneSession { ready, playing: state.playing() })
                        {
                            log::warn!("send CarPlay session state to iAP2 bridge: {error}");
                            bridge_tx = None;
                        }
                    }
                    NativeEvent::DetachBridge => {
                        bridge_tx = None;
                    }
                    NativeEvent::PhoneNowPlaying(update) => {
                        if let Some(snapshot) = state.update_from_csm(&update)
                            && let Some(tx) = bridge_tx.as_ref()
                            && tx.send(AppToProbe::NowPlaying(snapshot)).is_err()
                        {
                            bridge_tx = None;
                        }
                    }
                    NativeEvent::PhoneArtwork(Some(bytes)) => {
                        if bytes.is_empty() || bytes.len() > MAX_ARTWORK_BYTES {
                            log::warn!("ignoring native artwork with invalid size {}", bytes.len());
                            continue;
                        }
                        if let Err(err) = write_artwork_atomic(&artwork_path, &bytes) {
                            log::warn!("write native artwork {}: {err}", artwork_path.display());
                            continue;
                        }
                        artwork_seq += 1;
                        has_artwork = true;
                        if let Some(tx) = bridge_tx.as_ref()
                            && tx
                                .send(AppToProbe::Artwork {
                                    seq: artwork_seq,
                                    path: Some(artwork_path_str.clone()),
                                })
                                .is_err()
                        {
                            bridge_tx = None;
                        }
                    }
                    NativeEvent::PhoneArtwork(None) => {
                        if has_artwork {
                            remove_artwork(&artwork_path);
                            has_artwork = false;
                            artwork_seq += 1;
                            if let Some(tx) = bridge_tx.as_ref()
                                && tx
                                    .send(AppToProbe::Artwork {
                                        seq: artwork_seq,
                                        path: None,
                                    })
                                    .is_err()
                            {
                                bridge_tx = None;
                            }
                        }
                    }
                    NativeEvent::PhoneCleared => {
                        if has_artwork {
                            remove_artwork(&artwork_path);
                            has_artwork = false;
                            artwork_seq += 1;
                            if let Some(tx) = bridge_tx.as_ref()
                                && tx
                                    .send(AppToProbe::Artwork {
                                        seq: artwork_seq,
                                        path: None,
                                    })
                                    .is_err()
                            {
                                bridge_tx = None;
                            }
                        }
                        if let Some(snapshot) = state.clear_phone()
                            && let Some(tx) = bridge_tx.as_ref()
                            && tx.send(AppToProbe::NowPlaying(snapshot)).is_err()
                        {
                            bridge_tx = None;
                        }
                    }
                    NativeEvent::AlsaPlaying(playing) => {
                        if let Some(snapshot) = state.set_alsa_playing(playing)
                            && let Some(tx) = bridge_tx.as_ref()
                            && tx.send(AppToProbe::NowPlaying(snapshot)).is_err()
                        {
                            bridge_tx = None;
                        }
                    }
                }
            }
        }
    }
    if has_artwork {
        remove_artwork(&artwork_path);
    }
}

pub(crate) struct NativeBridgeGuard(CarManager);

impl Drop for NativeBridgeGuard {
    fn drop(&mut self) {
        if let Some(events) = self.0.0.native_events.get() {
            let _ = events.send(NativeEvent::DetachBridge);
        }
    }
}
fn default_assistant_mode(channel: crate::config::SiriReplyChannel) -> openlife_md::AssistantMode {
    match channel {
        crate::config::SiriReplyChannel::Auto | crate::config::SiriReplyChannel::Ch4 => openlife_md::AssistantMode::TtsHalfDuplex,
        crate::config::SiriReplyChannel::Ch5 => openlife_md::AssistantMode::VrHalfDuplex,
        crate::config::SiriReplyChannel::Ch5Duplex => openlife_md::AssistantMode::VrFullDuplex,
    }
}

fn assistant_mode_code(mode: openlife_md::AssistantMode) -> u8 {
    match mode {
        openlife_md::AssistantMode::TtsHalfDuplex => 0,
        openlife_md::AssistantMode::VrHalfDuplex => 1,
        openlife_md::AssistantMode::VrFullDuplex => 2,
    }
}

#[derive(Clone)]
pub(crate) struct CarManager(pub(crate) Arc<Inner>);
impl CarManager {
    pub(crate) fn bind_diagnostics(&self, diagnostics: Arc<crate::diagnostics::Diagnostics>) {
        self.0.diagnostics.get_or_init(|| diagnostics);
    }
    pub(crate) fn trace_diagnostics(&self) -> Option<&Arc<crate::diagnostics::Diagnostics>> {
        self.0.diagnostics.get()
    }
    pub(crate) fn timeline(&self, direction: &'static str, event: &'static str, fields: impl FnOnce() -> serde_json::Value) {
        if let Some(d) = self.trace_diagnostics() {
            d.timeline(direction, event, fields);
        }
    }
    pub fn new(config: Config) -> Self {
        let outlet = Arc::new(Outlet::new());
        let assistant_mode = default_assistant_mode(config.siri_reply_channel);
        let cached_channel = load_cached_channel(&config);
        Self(Arc::new(Inner {
            diagnostics: Default::default(),
            trace: openlife_trace::Diagnostics::new(openlife_trace::Role::Md),
            arbiter: AudioArbiter::new(&config),
            sink: outlet.sink(),
            outlet,
            session: Mutex::default(),
            control: Mutex::default(),
            idr_requested: AtomicBool::new(false),
            renderer: None,
            next_call: watch::Sender::new(config.telephony_mode),
            next_hangup_recovery: watch::Sender::new(config.hangup_recovery),
            next_native_media: watch::Sender::new(config.native_media),
            config,
            start: Instant::now(),
            ready: AtomicBool::new(false),
            video_ready: AtomicBool::new(false),
            video_enabled: AtomicBool::new(false),
            video_frames: AtomicU64::new(0),
            video_bytes: AtomicU64::new(0),
            video_rejected: AtomicU64::new(0),
            video_source: Mutex::new(VideoSource::default()),
            input: Input::default(),
            pairing: Pairing::default(),
            diagnostic_navigation_until_ms: AtomicU64::new(0),
            tbt_subscribed: AtomicBool::new(false),
            assistant_mode: std::sync::atomic::AtomicU8::new(assistant_mode_code(assistant_mode)),
            channel: Mutex::new(ChannelState {
                current: None,
                cached: cached_channel,
            }),
            metadata: Mutex::default(),
            main_audio_recovery: super::main_audio_recovery::MainAudioRecovery::default(),
            usb_alsa_media: std::sync::OnceLock::new(),
            native_events: std::sync::OnceLock::new(),
        }))
    }
    pub(crate) fn native_usb(&self) -> bool {
        self.0.usb_alsa_media.get().is_some()
    }
    pub(crate) fn usb_alsa_media(&self) -> Option<Arc<crate::audio::usb_alsa::UsbAlsaMedia>> {
        self.0.usb_alsa_media.get().cloned()
    }
    pub(crate) fn set_usb_alsa_media(&self, media: Arc<crate::audio::usb_alsa::UsbAlsaMedia>) {
        let _ = self.0.usb_alsa_media.set(media);
    }
    pub(crate) fn preferred_media_sample_rate(&self) -> Option<u32> {
        self.usb_alsa_media()?.probe_rate()
    }
    pub(crate) fn media_ended(&self) {
        if let Some(alsa) = self.usb_alsa_media() {
            alsa.ended();
        } else {
            self.sink().media(openlife_md::Media::Ended);
        }
    }
    pub(crate) fn media_pause(&self) {
        if let Some(alsa) = self.usb_alsa_media() {
            alsa.pause();
        }
    }
    pub(crate) fn media_discard(&self) {
        if let Some(alsa) = self.usb_alsa_media() {
            alsa.discard();
        }
    }
    pub(crate) fn attach_native_bridge(
        &self,
        tx: mpsc::UnboundedSender<crate::carlife_output::native_bridge::AppToProbe>,
    ) -> NativeBridgeGuard {
        if let Some(events) = self.0.native_events.get() {
            let _ = events.send(NativeEvent::AttachBridge(tx));
        }
        NativeBridgeGuard(self.clone())
    }
    pub(crate) fn update_native_now_playing(&self, update: &catplay_csm::msg::NowPlayingUpdate) {
        if let Some(events) = self.0.native_events.get() {
            let _ = events.send(NativeEvent::PhoneNowPlaying(Box::new(update.clone())));
        }
    }
    pub(crate) fn update_native_artwork(&self, bytes: Vec<u8>) {
        if let Some(events) = self.0.native_events.get() {
            let _ = events.send(NativeEvent::PhoneArtwork(Some(bytes)));
        }
    }
    pub(crate) fn clear_native_artwork(&self) {
        if let Some(events) = self.0.native_events.get() {
            let _ = events.send(NativeEvent::PhoneArtwork(None));
        }
    }
    #[cfg(test)]
    pub(crate) fn spawn_native_actor_at(&self, artwork_path: std::path::PathBuf) -> tokio::task::JoinHandle<()> {
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = self.0.native_events.set(tx);
        tokio::spawn(run_native_now_playing_actor_at(
            rx,
            self.0.next_native_media.subscribe(),
            artwork_path,
        ))
    }
    pub(crate) fn set_native_alsa_playing(&self, playing: bool) {
        if let Some(events) = self.0.native_events.get() {
            let _ = events.send(NativeEvent::AlsaPlaying(playing));
        }
    }
    pub(crate) fn reset_native_now_playing(&self) {
        if let Some(events) = self.0.native_events.get() {
            let _ = events.send(NativeEvent::PhoneCleared);
        }
    }
    pub(crate) fn arbiter(&self) -> &AudioArbiter {
        &self.0.arbiter
    }
    pub(crate) fn sink(&self) -> &Arc<Sink> {
        &self.0.sink
    }
    pub(crate) fn session(&self) -> Option<SessionHandle> {
        self.0
            .session
            .lock()
            .expect("session mutex poisoned")
            .clone()
    }
    pub fn with_renderer(config: Config, renderer: crate::connection_ui::RenderFrame) -> Self {
        let mut link = Self::new(config);
        Arc::get_mut(&mut link.0)
            .expect("new unshared link")
            .renderer = Some(renderer);
        link
    }
    pub fn config(&self) -> &Config {
        &self.0.config
    }
    pub(crate) fn hangup_recovery(&self) -> crate::config::HangupRecoveryConfig {
        *self.0.next_hangup_recovery.borrow()
    }
    pub(crate) fn assistant_mode(&self) -> openlife_md::AssistantMode {
        match self.0.assistant_mode.load(Ordering::Acquire) {
            1 => openlife_md::AssistantMode::VrHalfDuplex,
            2 => openlife_md::AssistantMode::VrFullDuplex,
            _ => openlife_md::AssistantMode::TtsHalfDuplex,
        }
    }
    pub(crate) fn cached_channel(&self) -> Option<String> {
        self.0
            .channel
            .lock()
            .expect("channel mutex poisoned")
            .cached
            .clone()
    }
    pub(crate) fn set_channel_id(&self, channel: Option<&str>, monitor: &Monitor) {
        let normalized = normalize_channel(channel);
        self.set_channel_assistant_mode(openlife_profiles::resolve(normalized.as_deref()).audio.assistant);
        let (current, cached, changed) = {
            let mut state = self.0.channel.lock().expect("channel mutex poisoned");
            state.current = normalized.clone();
            let changed = match &normalized {
                Some(ch) if state.cached.as_deref() != Some(ch.as_str()) => {
                    state.cached = Some(ch.clone());
                    true
                }
                _ => false,
            };
            (state.current.clone(), state.cached.clone(), changed)
        };
        if changed && let Some(ch) = cached.as_deref() {
            save_cached_channel(self.config(), ch);
        }
        monitor
            .diagnostics()
            .set_status("carlife_channel", json!({"current": current, "cached": cached}));
    }
    pub(crate) fn set_channel_assistant_mode(&self, mode: openlife_md::AssistantMode) {
        if self.config().siri_reply_channel == crate::config::SiriReplyChannel::Auto {
            self.0
                .assistant_mode
                .store(assistant_mode_code(mode), Ordering::Release);
        }
    }
    pub(crate) fn send_command(&self, command: HostCommand) -> AppResult<()> {
        let trace = match &command {
            HostCommand::Assistant(openlife_md::AssistantCommand::Data { .. }) => None,
            HostCommand::Assistant(intent)
                if self
                    .trace_diagnostics()
                    .is_some_and(|d| d.timeline_enabled()) =>
            {
                Some(format!("{intent:?}"))
            }
            _ => None,
        };
        let result = self
            .0
            .session
            .lock()
            .expect("session mutex poisoned")
            .as_ref()
            .map(|session| session.try_send(command));
        if let Some(intent) = trace {
            use tokio::sync::mpsc::error::TrySendError;
            let stage = match &result {
                None => "offline",
                Some(Ok(())) => "queued",
                Some(Err(TrySendError::Full(_))) => "full",
                Some(Err(TrySendError::Closed(_))) => "closed",
            };
            self.timeline("app->MD", "assistant.command", || json!({"intent":intent,"stage":stage}));
        }
        result.ok_or("OpenLife session unavailable")??;
        Ok(())
    }
    pub fn start(&self) -> Instant {
        self.0.start
    }
    pub fn ready(&self) -> bool {
        self.0.ready.load(Ordering::Acquire)
    }
    // C2A requires the car's display information before admitting an iPhone.
    // CarLife supplies it during encoder initialization, before VIDEO_START.
    pub(crate) fn carplay_ready(&self) -> bool {
        self.ready() && self.0.video_ready.load(Ordering::Acquire)
    }
    pub(crate) fn voice_ready(&self) -> bool {
        self.0.video_ready.load(Ordering::Acquire)
    }
    pub fn pairing(&self) -> Pairing {
        self.0.pairing.clone()
    }
    fn native_phone_session(&self, ready: bool) {
        if let Some(events) = self.0.native_events.get()
            && let Err(error) = events.send(NativeEvent::PhoneSession(ready))
        {
            log::warn!("notify native media worker of CarPlay session change: {error}");
        }
    }
    pub fn record_phone(&self, owner: u64) {
        let mut source = self
            .0
            .video_source
            .lock()
            .expect("video source mutex poisoned");
        if source.owner != Some(owner) {
            self.switch_phone_audio(Some(owner));
            self.record_metadata(owner);
            if source.receiver != Some(owner) {
                source.receiver = Some(owner);
                source.stream = None;
            }
            source.owner = Some(owner);
            self.retire_phone_video(&mut source);
            self.native_phone_session(true);
        }
    }
    pub fn release_phone(&self, owner: u64) -> bool {
        let mut source = self
            .0
            .video_source
            .lock()
            .expect("video source mutex poisoned");
        self.release_metadata(owner);
        if source.receiver == Some(owner) {
            source.receiver = None;
            source.stream = None;
            self.0.sink.stream(false);
        }
        if source.owner != Some(owner) {
            return false;
        }
        self.switch_phone_audio(None);
        source.owner = None;
        self.retire_phone_video(&mut source);
        self.native_phone_session(false);
        true
    }
    pub fn open_phone(&self, owner: u64) {
        let mut source = self
            .0
            .video_source
            .lock()
            .expect("video source mutex poisoned");
        if source.receiver != Some(owner) {
            source.receiver = Some(owner);
            source.stream = None;
            self.retire_phone_video(&mut source);
        }
    }
    pub(crate) fn hu_sample(&self) -> Option<serde_json::Value> {
        self.0.trace.handshake()
    }
    pub async fn run(
        &self,
        shared: AirPlayServerShared,
        monitor: Monitor,
        actions: mpsc::Receiver<DiagnosticAction>,
        mut shutdown: watch::Receiver<bool>,
    ) -> AppResult<()> {
        self.bind_diagnostics(monitor.diagnostics().clone());
        let weak = Arc::downgrade(&self.0);
        let _projection_led = crate::projection_led::ProjectionLed::start(move || {
            let car = CarManager(weak.upgrade()?);
            Some(crate::projection_led::LedState {
                // reset_session clears readiness before retiring the phone video.
                projecting: car.phone_projection_active(),
                car_ready: car.carplay_ready(),
            })
        });
        let native_usb = self.config().carlife_transport == crate::config::CarLifeTransport::Usb
            && std::path::Path::new("/run/p2l/iphone-mode").try_exists()?;
        let native_usb_audio = native_usb
            && self.config().native_media.audio_route == crate::config::NativeMediaAudioRoute::UsbAudio;
        let _native_actor = if native_usb_audio {
            let (tx, rx) = mpsc::unbounded_channel();
            let _ = self.0.native_events.set(tx);
            let actor = catplay_util::spawn(run_native_now_playing_actor(rx, self.0.next_native_media.subscribe()));
            let link = self.clone();
            let alsa = crate::audio::usb_alsa::UsbAlsaMedia::start_system_with_callback(Arc::new(move |playing| {
                link.set_native_alsa_playing(playing);
            }));
            self.set_usb_alsa_media(alsa);
            Some(actor)
        } else {
            None
        };
        let usb_ready = if native_usb { "iAP2 native CarLife bulk" } else { "/dev/usb_accessory" };
        monitor.diagnostics().set_status("system_ownership", serde_json::json!({"network":"system","bluetooth":"BlueZ hci0","usb_gadget":"system","usb_ready":format!("{usb_ready} then HU_VERSION and VIDEO_INIT/START"),"application_guardian":false,"physical_hu_playback_confirmed":false}));
        let host = Host {
            native_usb,
            link: self.clone(),
            shared: shared.clone(),
            monitor: monitor.clone(),
        };
        let mut session = std::pin::pin!(host.serve(false));
        let mut connection_ui = ConnectionUi::spawn(
            self.config().playback.max_video_fps,
            self.0
                .renderer
                .clone()
                .expect("c2a supplies the official renderer"),
        )?;
        let mut input = self.0.input.spawn(monitor.clone());
        let diagnostic = tokio::spawn(self.clone().diagnostics(actions, monitor.clone()));
        let mut next_ui = Instant::now();
        let mut next_request = next_ui;
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_status = Instant::now();
        let mut last_status_video_frames = 0;

        let outcome: AppResult<()> = async {
            loop {
                let result = tokio::select! {
                    result = &mut session => Some(result),
                    changed = shutdown.changed() => {
                        changed?;
                        if *shutdown.borrow() {
                            if !self.ready() {
                                return Ok(());
                            }
                            // The session must keep polling while the recorder closes.
                            return tokio::select! {
                                result = &mut session => result,
                                release = tokio::time::timeout(Duration::from_millis(250), self.release_recorder()) => {
                                    release.map_err(|e| format!("CarLife microphone release write deadline: {e}"))?
                                }
                            };
                        }
                        None
                    }
                    result = &mut input => {
                        result??;
                        return Err("CarLife input worker stopped".into());
                    }
                    _ = self.arbiter().changed() => self.drive_audio().err().map(Err),
                    _ = tick.tick() => None,
                };
                if let Some(result) = result {
                    match result {
                        Ok(()) => log::warn!("CarLife HU disconnected, waiting for a new connection"),
                        Err(error) => monitor.error("CarLife HU connection failed, retrying", &error),
                    }
                    // Drop the old transport and its OpenLife feeds before resetting the host.
                    session.set(host.serve(true));
                    self.reset_session();

                    next_request = Instant::now();
                }
                self.drive_metadata()?;
                if let Err(error) = self.expire_diagnostic_hud() {
                    monitor.error("expire CarLife HUD diagnostic", &error);
                    self.0
                        .diagnostic_navigation_until_ms
                        .store(0, Ordering::Release);
                }
                let now = Instant::now();
                if now >= next_ui {
                    next_ui = now + Duration::from_millis(100);
                    connection_ui.select(self.ui_state());
                    if let Some(error) = connection_ui.poll().await? {
                        monitor.error("connection UI", &error);
                    }
                    if connection_ui.state() != &UiState::Hidden
                        && self.0.video_enabled.load(Ordering::Acquire)
                        && let Some(frame) = connection_ui.frame()
                    {
                        self.ui_video(frame, self.start().elapsed().as_millis() as u32);
                    }
                    if self.0.idr_requested.load(Ordering::Acquire) && now >= next_request {
                        self.request_idr(&shared);
                        next_request = now + Duration::from_millis(1500);
                    }
                }
                let window = now.duration_since(last_status);
                if window >= Duration::from_secs(1) {
                    let frames = self.0.video_frames.load(Ordering::Relaxed);
                    let fps = (frames - last_status_video_frames) as f64 / window.as_secs_f64();
                    self.publish_status(&monitor, &connection_ui, frames, fps);
                    last_status_video_frames = frames;
                    last_status = now;
                }
            }
        }
        .await;
        self.reset_session();
        if let Some(alsa) = self.0.usb_alsa_media.get() {
            alsa.shutdown();
        }
        drop(_native_actor);
        input.abort();
        diagnostic.abort();
        if let Err(error) = diagnostic.await {
            if !error.is_cancelled() {
                monitor.error("stop CarLife diagnostic worker", &error);
            }
        }
        if let Err(error) = &outcome {
            log::error!("CarLife session stopped: {error:#?}");
        }
        if let Err(error) = connection_ui.shutdown().await {
            monitor.error("connection UI shutdown", &error);
        }
        outcome
    }

    pub(crate) fn reset_session(&self) {
        let inner = &self.0;
        inner.ready.store(false, Ordering::Release);
        inner.channel.lock().expect("channel mutex poisoned").current = None;
        if inner
            .session
            .lock()
            .expect("session mutex poisoned")
            .take()
            .is_none()
        {
            return;
        }
        inner.video_ready.store(false, Ordering::Release);
        inner.video_enabled.store(false, Ordering::Release);
        inner.tbt_subscribed.store(false, Ordering::Release);
        inner
            .diagnostic_navigation_until_ms
            .store(0, Ordering::Release);
        inner.assistant_mode.store(
            assistant_mode_code(default_assistant_mode(self.config().siri_reply_channel)),
            Ordering::Release,
        );

        inner.main_audio_recovery.cancel_waiting(None, "session reset");
        if let Some((control, _worker)) = inner.control.lock().expect("control mutex poisoned").take() {
            // Serialize retirement with SETUP/RECORD and stream creation, including
            // requests already queued when the transport went away.
            let phones = control
                .phones
                .lock()
                .expect("phone sessions mutex poisoned")
                .take()
                .expect("active HU");
            for (phone, session) in phones {
                session.close(RtspError::UnexpectedState("CarLife session disconnected".into()));
                self.release_phone(phone);
            }
        }
        self.reset_speech();
        let mut source = inner
            .video_source
            .lock()
            .expect("video source mutex poisoned");
        *source = VideoSource::default();
        inner.idr_requested.store(false, Ordering::Release);
        inner.input.retire();
    }

    fn publish_status(&self, monitor: &Monitor, ui: &ConnectionUi, frames: u64, fps: f64) {
        let diagnostics = monitor.diagnostics();

        let rejected = self.0.video_rejected.load(Ordering::Relaxed);
        let state = if self.0.video_enabled.load(Ordering::Acquire) {
            "Streaming"
        } else if self.ready() {
            "Ready"
        } else {
            "Connecting"
        };
        diagnostics.set_status("carlife_transport", self.0.trace.status(self.trace_mode()));
        let (current_channel, cached_channel) = {
            let state = self.0.channel.lock().expect("channel mutex poisoned");
            (state.current.clone(), state.cached.clone())
        };
        diagnostics.set_status(
            "carlife_channel",
            json!({
                "current": current_channel,
                "cached": cached_channel,
            }),
        );
        let live_media = *self.0.next_native_media.borrow();
        diagnostics.set_status(
            "native_media",
            json!({
                "applied_audio_route": self.config().native_media.audio_route,
                "usb_audio_active": self.native_usb(),
                "artwork_enabled": live_media.artwork_enabled,
                "lyric_filter_credits": live_media.lyric_filter_credits,
                "lyric_marquee": live_media.lyric_marquee,
                "lyric_marquee_width": live_media.lyric_marquee_width,
            }),
        );
        diagnostics.set_status(
            "connection_ui",
            json!({
                "state": state_label(ui.state()),
                "cached_frame_bytes": ui.frame().map(|f| f.len()).unwrap_or(0),
                "renderer": "CatPlay UiRenderer/catplay_fb",
            }),
        );
        diagnostics.set_status(
            "video_queue",
            json!({
                "rejected": rejected,
                "awaiting_idr": self.0.idr_requested.load(Ordering::Relaxed),
            }),
        );
        diagnostics.set_status(
            "carlife",
            json!({
                "attached": self.ready(),
                "physical_hu_playback_confirmed": false,
                "state": state,
                "video_frames": frames,
                "video_queued_fps": (fps * 10.0).round() / 10.0,
                "video_bytes": self.0.video_bytes.load(Ordering::Relaxed),
                "video_rejected": rejected,
            }),
        );
        self.publish_audio_status(monitor);
    }
}
use super::{
    nav::NavSession,
    proxy_screen::Screen,
    tx_adapter::{Control, Request, TxAdapterOp},
};
use crate::audio::{
    Role,
    audio_proxy::{Player, Recorder},
};

impl CarManager {
    pub(crate) fn phone_session(&self, phone: u64) -> Option<catplay_carplay::carplay_rx::AirPlayReceiverHandleRef> {
        let control = self.0.control.lock().expect("control mutex poisoned");
        let (control, _) = control.as_ref()?;
        let phones = control.phones.lock().expect("phone sessions mutex poisoned");
        phones.as_ref()?.get(&phone).cloned()
    }

    pub(crate) fn control(&self) -> Option<Control> {
        let control = self.0.control.lock().expect("control mutex poisoned");
        if self.carplay_ready() {
            control.as_ref().map(|(channel, _)| channel.clone())
        } else {
            None
        }
    }

    pub(crate) fn start_control(&self, monitor: Monitor) {
        let (tx, mut rx) = mpsc::unbounded_channel::<Request>();
        let control = Control {
            tx,
            phones: Arc::new(Mutex::new(Some(Default::default()))),
        };
        let phones = control.phones.clone();
        let weak = Arc::downgrade(&self.0);
        let worker = catplay_util::spawn(async move {
            while let Some(Request { phone, op, done }) = rx.recv().await {
                let Some(inner) = weak.upgrade() else { break };
                let link = CarManager(inner);
                let mut active = phones.lock().expect("phone sessions mutex poisoned");
                let Some(phones) = active.as_mut() else { break };
                match op {
                    TxAdapterOp::Setup => link.open_phone(phone),
                    TxAdapterOp::Record => link.record_phone(phone),
                    TxAdapterOp::Release => {
                        if phones.remove(&phone).is_some() {
                            link.release_phone(phone);
                        }
                    }
                    TxAdapterOp::Modes { speech, phone_call } => {
                        link.speech_mode(phone, speech);
                        let hangup = link.phone_call_mode(phone, phone_call);
                        if phone_call {
                            link.0.main_audio_recovery.cancel_waiting(Some(phone), "call active");
                        } else if speech.mode != catplay_carplay::modes::SpeechMode::None {
                            link.0.main_audio_recovery.cancel_waiting(Some(phone), "speech active");
                        }
                        if hangup && let Some(session) = phones.get(&phone).cloned() {
                            link.0.main_audio_recovery.start_hangup(&link, phone, session, &monitor);
                        }
                    }
                    TxAdapterOp::Screen(reply) => respond(phone, reply, Box::new(Screen::new(link.clone(), monitor.clone(), phone))),
                    TxAdapterOp::Audio {
                        id,
                        role,
                        pcm,
                        duplex,
                        reply,
                    } => {
                        let mut player = Player::new(link.clone(), phone, id, role, pcm, monitor.clone());
                        if duplex && matches!(role, Role::Speech) {
                            player.enable_duplex_speech(phone);
                        }
                        respond(phone, reply, Box::new(player));
                    }
                    TxAdapterOp::Microphone { id, role, session, reply } => respond(
                        phone,
                        reply,
                        Box::new(Recorder::new(link.clone(), phone, id, role, session, monitor.clone())),
                    ),
                    TxAdapterOp::Iap2(mfi, reply) => {
                        respond(phone, reply, Box::new(NavSession::new(mfi, monitor.clone(), link.clone(), phone)))
                    }
                }
                if let Some(done) = done {
                    respond(phone, done, ());
                }
            }
        });
        *self.0.control.lock().expect("control mutex poisoned") = Some((control, worker));
    }
}
fn respond<T>(phone: u64, reply: tokio::sync::oneshot::Sender<T>, value: T) {
    if reply.send(value).is_err() {
        log::debug!("phone {phone} cancelled control request before reply");
    }
}

#[cfg(test)]
use {
    bytes::Bytes,
    openlife_md::{Message, link::Delegate, service as id},
};
#[cfg(test)]
#[path = "../../tests/carlife_identity.rs"]
mod carlife_identity_tests;

#[cfg(test)]
#[path = "../../tests/microphone_lifecycle.rs"]
mod microphone_lifecycle_tests;

#[cfg(test)]
#[path = "../../tests/connection_video.rs"]
mod connection_video_tests;

#[cfg(test)]
#[path = "../../tests/video_limit.rs"]
mod video_limit_tests;

#[cfg(test)]
#[path = "../../tests/carlife_trace.rs"]
mod carlife_trace_tests;
#[cfg(test)]
#[path = "../../tests/peer.rs"]
pub(crate) mod peer;

#[cfg(test)]
#[path = "../../tests/reconnect.rs"]
mod reconnect_tests;

#[cfg(test)]
#[path = "../../tests/call_selection.rs"]
mod call_selection_tests;

#[cfg(test)]
mod channel_cache_tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn cached_channel_persists_across_restarts_and_clears_only_current_on_reset() {
        let dir = TempDir(std::path::PathBuf::from(format!(
            "/tmp/lycarplay-channel-test-{}",
            std::process::id()
        )));
        std::fs::create_dir_all(&dir.0).unwrap();
        let config = Config {
            persist_dir: dir.0.clone(),
            ..Config::default()
        };
        let monitor = Monitor::new(crate::diagnostics::Diagnostics::new());

        let first = CarManager::new(config.clone());
        assert_eq!(first.cached_channel(), None);
        first.set_channel_id(Some("  20772104\n"), &monitor);
        assert_eq!(first.cached_channel().as_deref(), Some("20772104"));
        let status = monitor.diagnostics().status()["sections"]["carlife_channel"].clone();
        assert_eq!(status, json!({"current": "20772104", "cached": "20772104"}));

        // Invalid input must not overwrite cached channel.
        first.set_channel_id(Some("bad channel"), &monitor);
        assert_eq!(first.cached_channel().as_deref(), Some("20772104"));

        // A fresh CarManager simulates process restart and loads the persisted channel.
        let second = CarManager::new(config);
        assert_eq!(second.cached_channel().as_deref(), Some("20772104"));
        second.set_channel_id(Some("20772104"), &monitor);
        second.reset_session();
        let state = second.0.channel.lock().unwrap();
        assert_eq!(state.current, None);
        assert_eq!(state.cached.as_deref(), Some("20772104"));
    }
}
