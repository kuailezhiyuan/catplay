//! Music belongs to the USB audio source even before the HU identifies itself.
//! OpenLife's with_bluetooth_music only takes effect after a Honda channel report.
use openlife_md::{
    AudioProfile, CallMode, Command, HandshakeEvent, HandshakeStep, InputEvent, ModuleControl, SessionAction, SessionBehavior,
    SessionEvent, Subscriptions, VideoProfile, now_playing::Track,
};
use openlife_profiles::ProfileBehavior;
use std::time::{Duration, Instant};

pub(super) struct NativeProfile(pub(super) ProfileBehavior);

impl SessionBehavior for NativeProfile {
    fn carlife_music(&self) -> bool {
        false
    }

    fn handshake(&mut self, event: HandshakeEvent<'_>) -> Vec<HandshakeStep> {
        self.0.handshake(event)
    }
    fn subscriptions(&self) -> Subscriptions {
        self.0.subscriptions()
    }
    fn video_profile(&self) -> VideoProfile {
        self.0.video_profile()
    }
    fn audio_profile(&self) -> AudioProfile {
        self.0.audio_profile()
    }
    fn call_changed(&mut self, mode: Option<CallMode>) {
        self.0.call_changed(mode);
    }
    fn feature_configs(&mut self, configs: &[(String, i32)]) {
        self.0.feature_configs(configs);
    }
    fn media_max_age(&self) -> Option<Duration> {
        self.0.media_max_age()
    }
    fn filters_media(&self) -> bool {
        self.0.filters_media()
    }
    fn filter_media(&mut self, track: &mut Track, art: &mut Option<Vec<u8>>) {
        self.0.filter_media(track, art);
    }
    fn vr_running_reported(&mut self, now: Instant) {
        self.0.vr_running_reported(now);
    }
    fn module_command(&self, control: ModuleControl) -> Option<Command> {
        self.0.module_command(control)
    }
    fn accept_module_command(&mut self, now: Instant, command: Command) -> bool {
        self.0.accept_module_command(now, command)
    }
    fn tts_requires_navi(&self) -> bool {
        self.0.tts_requires_navi()
    }
    fn accept_input(&mut self, now: Instant, event: &InputEvent) -> bool {
        self.0.accept_input(now, event)
    }
    fn next_deadline(&self) -> Option<Instant> {
        self.0.next_deadline()
    }
    fn on_event(&mut self, now: Instant, event: SessionEvent) -> Vec<SessionAction> {
        if let SessionEvent::VideoEncoder(state) = &event {
            println!("[CarLife] native video encoder {state:?}");
        }
        self.0.on_event(now, event)
    }
}
