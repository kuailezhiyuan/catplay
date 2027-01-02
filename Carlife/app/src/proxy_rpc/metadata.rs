//! Keep source replacement and submission under the same lock. A retired iAP2
//! callback cannot publish after its replacement clears the previous phone.
use crate::carlife_output::native_bridge::{NativeNowPlaying, NativePlaybackStatus};
use crate::proxy_rpc::car_manager::CarManager;
use crate::{AppResult, proxy_rpc::metadata_mapping::MetadataAdapter};
use catplay_csm::msg::{NowPlayingUpdate, PlaybackStatus};
use openlife_md::{HostCommand, HostNavigation, NowPlaying, SessionHandle};
use serde_json::json;
use std::{sync::MutexGuard, time::Instant};
use tokio::sync::mpsc::error::TrySendError;

#[derive(Default)]
pub(crate) struct NativeNowPlayingState {
    pid: Option<u64>,
    title: Option<String>,
    last_real_title: Option<String>,
    filter_credits: bool,
    artist: Option<String>,
    album: Option<String>,
    app_name: Option<String>,
    app_bundle_id: Option<String>,
    duration_ms: Option<u32>,
    elapsed_ms: Option<u32>,
    phone_status: NativePlaybackStatus,
    phone_speed: u16,
    alsa_playing: bool,
    last_published: Option<NativeNowPlaying>,
}

/// 33 credit roles matching XingGeCarLife's `CarLifeLyricText.creditRoles`.
const CREDIT_ROLES: &[&str] = &[
    "作词", "作曲", "编曲", "制作人", "制作", "出品", "混音", "母带", "监制", "统筹",
    "配唱", "和声", "录音", "吉他", "贝斯", "鼓", "键盘", "弦乐", "管乐", "音乐制作",
    "Lyrics", "Composer", "Composed", "Written", "Produced", "Producer", "Arranger",
    "Arranged", "Mixing", "Mixed", "Mastering", "Recording", "Vocals",
];

pub(crate) fn is_credits_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    for &role in CREDIT_ROLES {
        let rest = if role.is_ascii() {
            let Some(prefix) = trimmed.get(..role.len()) else { continue };
            if !prefix.eq_ignore_ascii_case(role) {
                continue;
            }
            &trimmed[role.len()..]
        } else {
            let Some(rest) = trimmed.strip_prefix(role) else { continue };
            rest
        };
        let rest = rest.trim_start();
        if rest.starts_with(':') || rest.starts_with('：') {
            return true;
        }
        if role.is_ascii()
            && let Some(after_by) = rest.get(..3)
            && after_by.eq_ignore_ascii_case("by ")
        {
            return true;
        }
    }
    false
}

impl NativeNowPlayingState {
    pub(crate) fn with_filter_credits(filter_credits: bool) -> Self {
        Self {
            filter_credits,
            ..Self::default()
        }
    }

    pub(crate) fn set_filter_credits(&mut self, enabled: bool) -> Option<NativeNowPlaying> {
        if self.filter_credits == enabled {
            return None;
        }
        self.filter_credits = enabled;
        self.take_publishable(false)
    }

    pub(crate) fn update_from_csm(&mut self, update: &NowPlayingUpdate) -> Option<NativeNowPlaying> {
        if let Some(item) = update.media_item_attributes.as_ref() {
            if let Some(pid) = item.media_item_persistent_identifier {
                if self.pid.is_some() && self.pid != Some(pid) {
                    self.title = None;
                    self.last_real_title = None;
                    self.artist = None;
                    self.album = None;
                    self.duration_ms = None;
                    self.elapsed_ms = None;
                }
                self.pid = Some(pid);
            }
            if let Some(title) = item.media_item_title.as_ref() {
                if !title.is_empty() && !is_credits_line(title) {
                    self.last_real_title = Some(title.clone());
                }
                self.title = Some(title.clone());
            }
            if let Some(artist) = item.media_item_artist.as_ref() {
                self.artist = Some(artist.clone());
            }
            if let Some(album) = item.media_item_album_title.as_ref() {
                self.album = Some(album.clone());
            }
            if let Some(duration) = item.media_item_playback_duration_in_milliseconds {
                self.duration_ms = Some(duration);
            }
        }
        if let Some(playback) = update.playback_attributes.as_ref() {
            if let Some(elapsed) = playback.playback_elapsed_time_in_milliseconds {
                self.elapsed_ms = Some(elapsed);
            }
            if let Some(app_name) = playback.playback_app_name.as_ref() {
                self.app_name = Some(app_name.clone());
            }
            if let Some(bundle_id) = playback.playback_app_bundle_id.as_ref() {
                self.app_bundle_id = Some(bundle_id.clone());
            }
            if let Some(status) = playback.playback_status {
                self.phone_status = match status {
                    PlaybackStatus::Playing | PlaybackStatus::SeekForward | PlaybackStatus::SeekBackward => NativePlaybackStatus::Playing,
                    PlaybackStatus::Paused => NativePlaybackStatus::Paused,
                    PlaybackStatus::Stopped => NativePlaybackStatus::Stopped,
                };
            }
            if let Some(speed) = playback.playback_speed {
                self.phone_speed = speed;
            }
        }
        self.take_publishable(false)
    }

    pub(crate) fn set_alsa_playing(&mut self, playing: bool) -> Option<NativeNowPlaying> {
        self.alsa_playing = playing;
        self.take_publishable(true)
    }

    pub(crate) fn clear_phone(&mut self) -> Option<NativeNowPlaying> {
        self.pid = None;
        self.title = None;
        self.last_real_title = None;
        self.artist = None;
        self.album = None;
        self.app_name = None;
        self.app_bundle_id = None;
        self.duration_ms = None;
        self.elapsed_ms = None;
        self.phone_status = NativePlaybackStatus::Stopped;
        self.phone_speed = 0;
        self.take_publishable(true)
    }

    fn effective_title(&self) -> Option<String> {
        let raw = self.title.as_deref();
        if self.filter_credits
            && raw.is_some_and(is_credits_line)
            && let Some(held) = self.last_real_title.as_ref()
        {
            return Some(held.clone());
        }
        raw.map(str::to_owned)
    }

    pub(crate) fn playing(&self) -> bool {
        self.alsa_playing || self.phone_status == NativePlaybackStatus::Playing
    }

    pub(crate) fn snapshot(&self) -> NativeNowPlaying {
        let effective = self.effective_title();
        if self.alsa_playing {
            let title = effective
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| Some("CarPlay".into()));
            let app_name = self
                .app_name
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| Some("CarPlay".into()));
            NativeNowPlaying {
                pid: self.pid.filter(|&p| p != 0).or(Some(1)),
                title,
                artist: self.artist.clone(),
                album: self.album.clone(),
                app_name,
                app_bundle_id: self.app_bundle_id.clone(),
                duration_ms: self.duration_ms,
                elapsed_ms: self.elapsed_ms,
                playback_status: NativePlaybackStatus::Playing,
                playback_speed: if self.phone_speed > 0 { self.phone_speed } else { 100 },
                alsa_active: true,
            }
        } else {
            let playback_status = if self.phone_status == NativePlaybackStatus::Paused {
                NativePlaybackStatus::Paused
            } else {
                NativePlaybackStatus::Stopped
            };
            NativeNowPlaying {
                pid: self.pid,
                title: effective,
                artist: self.artist.clone(),
                album: self.album.clone(),
                app_name: self.app_name.clone(),
                app_bundle_id: self.app_bundle_id.clone(),
                duration_ms: self.duration_ms,
                elapsed_ms: self.elapsed_ms,
                playback_status,
                playback_speed: 0,
                alsa_active: false,
            }
        }
    }

    fn take_publishable(&mut self, force: bool) -> Option<NativeNowPlaying> {
        let next = self.snapshot();
        if !force && self.last_published.as_ref() == Some(&next) {
            return None;
        }
        self.last_published = Some(next.clone());
        Some(next)
    }
}

// Only the current route and its latest card can follow a withdrawal.
// Retries belong to the original HU command queue.
struct Navigation {
    session: SessionHandle,
    pending: [Option<Pending>; 3],
}

// A withdrawal can still be waiting when a new phone opens the next epoch.
struct Pending {
    epoch: u64,
    event: HostNavigation,
    retries: u64,
}

fn identity(event: &HostNavigation) -> (&'static str, Option<u64>) {
    use HostNavigation::*;
    match event {
        SourceChanged => ("SourceChanged", None),
        RouteStarted(id) => ("RouteStarted", Some(id.0)),
        RouteEnded(id) => ("RouteEnded", Some(id.0)),
        TurnChanged(id, _) => ("TurnChanged", Some(id.0)),
        TurnPending(id) => ("TurnPending", Some(id.0)),
        TurnHidden(id) => ("TurnHidden", Some(id.0)),
    }
}

fn discard(link: &CarManager, pending: Option<Pending>, reason: &'static str) {
    if let Some(old) = pending {
        link.timeline("app", "navigation.discarded", || {
            let (kind, route_id) = identity(&old.event);
            json!({"epoch": old.epoch, "kind": kind, "route_id": route_id, "reason": reason, "retries": old.retries})
        });
    }
}

pub(crate) struct Metadata {
    phone: Option<u64>,
    epoch: u64,
    active: bool,
    navigation: Option<Navigation>,
    pub(crate) guide_tx: Option<tokio::sync::mpsc::Sender<openlife_md::wire::AssistantGuide>>,
    pub(crate) hud: Option<crate::diagnostics::probes::hud::DiagnosticHud>,
    pub(crate) adapter: MetadataAdapter,
}

impl Default for Metadata {
    fn default() -> Self {
        Self {
            phone: None,
            epoch: 0,
            active: false,
            navigation: None,
            guide_tx: None,
            hud: None,
            adapter: MetadataAdapter::new(crate::proxy_rpc::nav::DISPLAY_ID),
        }
    }
}

impl Metadata {
    pub(crate) fn route_active(&self) -> bool {
        self.adapter.navigation_active(Instant::now())
    }

    pub(crate) fn navigation_pending(&self) -> bool {
        self.navigation
            .as_ref()
            .is_some_and(|nav| nav.pending.iter().any(Option::is_some))
    }

    pub(crate) fn navigation(&mut self, link: &CarManager, event: HostNavigation, reason: &'static str) {
        use HostNavigation::*;
        let interrupted_test = self.hud.take().is_some_and(|hud| match hud.hide_guide() {
            Ok(hidden) => !hidden,
            Err(error) => {
                log::warn!("withdraw diagnostic guide on phone navigation: {error:#?}");
                false
            }
        });
        link.timeline("app", "navigation.generated", || {
            let (kind, route_id) = identity(&event);
            let mut fields = json!({
                "epoch": self.epoch, "kind": kind, "route_id": route_id, "reason": reason,
                "session": self.navigation.is_some(),
            });
            if let TurnChanged(_, turn) = &event {
                fields["action"] = json!(turn.action);
                fields["next_turn"] = json!(turn.next_turn);
                fields["remaining_m"] = json!(turn.remaining_distance);
                fields["total_m"] = json!(turn.total_distance);
            }
            fields
        });
        let Some(nav) = &mut self.navigation else {
            return;
        };
        let [withdraw, start, turn] = &mut nav.pending;
        let pending = Pending {
            epoch: self.epoch,
            event,
            retries: 0,
        };
        match pending.event {
            SourceChanged | RouteEnded(_) => {
                // Ending a route that never entered the FIFO must not replace
                // the withdrawal of the preceding route or phone.
                if pending.event == SourceChanged || start.is_none() {
                    discard(link, withdraw.replace(pending), "replaced");
                } else {
                    discard(link, Some(pending), "start_not_sent");
                }
                discard(link, start.take(), "withdrawn");
                discard(link, turn.take(), "withdrawn");
            }
            RouteStarted(_) => {
                // End the test first, even if the queued phone start is later
                // withdrawn before it can reach the head unit.
                if interrupted_test {
                    withdraw.get_or_insert(Pending {
                        epoch: self.epoch,
                        event: RouteEnded(crate::diagnostics::probes::hud::TEST_ROUTE),
                        retries: 0,
                    });
                }
                discard(link, start.replace(pending), "replaced");
                discard(link, turn.take(), "route_started");
            }
            TurnChanged(..) | TurnPending(_) | TurnHidden(_) => discard(link, turn.replace(pending), "replaced"),
        }
        self.flush_navigation(link);
    }

    fn drop_navigation(&mut self, link: &CarManager, reason: &'static str) {
        if let Some(nav) = self.navigation.take() {
            for slot in nav.pending {
                discard(link, slot, reason);
            }
        }
    }

    fn flush_navigation(&mut self, link: &CarManager) {
        if !link.ready() {
            self.drop_navigation(link, "not_ready");
            return;
        }
        let Some(nav) = &mut self.navigation else {
            return;
        };
        for slot in &mut nav.pending {
            let Some(Pending { epoch, event, retries }) = slot.take() else {
                continue;
            };
            let (kind, route_id) = identity(&event);
            let trace = |result: &'static str| {
                link.timeline(
                    "app->MD",
                    "navigation.enqueue",
                    || json!({"epoch": epoch, "kind": kind, "route_id": route_id, "result": result, "retries": retries}),
                );
            };
            match nav.session.try_send(HostCommand::Navigation(event)) {
                Ok(()) => trace("sent"),
                Err(error) => {
                    log::warn!("submit iAP2 navigation {kind} epoch {epoch} to OpenLife: {error}");
                    match error {
                        TrySendError::Full(command) => {
                            // A 100 ms tick retries the same slot. Report the first failure
                            // and the final retry count, without flooding the timeline.
                            if retries == 0 {
                                trace("full");
                            }
                            let HostCommand::Navigation(event) = command else {
                                unreachable!("only navigation commands are submitted")
                            };
                            *slot = Some(Pending {
                                epoch,
                                event,
                                retries: retries + 1,
                            });
                        }
                        TrySendError::Closed(_) => {
                            trace("closed");
                            self.drop_navigation(link, "closed");
                        }
                    }
                    return;
                }
            }
        }
    }

    pub(crate) fn playing(&self, link: &CarManager, item: NowPlaying) {
        link.0.sink.playing(item);
    }

    fn clear(&mut self, link: &CarManager, reason: &'static str) {
        // RECORD alone has no iAP2 source to withdraw.
        if !self.active {
            return;
        }
        self.navigation(link, HostNavigation::SourceChanged, reason);
        let reset = self.adapter.reset();
        if link.native_usb() {
            link.reset_native_now_playing();
        } else {
            for item in reset {
                self.playing(link, item);
            }
        }
        self.active = false;
        self.epoch += 1;
    }
}

impl CarManager {
    pub(crate) fn metadata_state(&self) -> MutexGuard<'_, Metadata> {
        self.0
            .metadata
            .lock()
            .expect("CarLife metadata mutex poisoned")
    }

    // Wireless SETUP opens iAP2 before RECORD. Reopening iAP2 on the same
    // receiver also starts a fresh source with no inherited CSM deltas.
    pub(crate) fn open_metadata(&self, phone: u64) -> u64 {
        let mut state = self.metadata_state();
        state.clear(self, "iap2_open");
        state.phone = Some(phone);
        state.active = true;
        self.timeline("app", "navigation.open", || json!({"epoch":state.epoch}));
        state.epoch
    }

    pub(crate) fn metadata_for(&self, epoch: u64) -> Option<MutexGuard<'_, Metadata>> {
        let state = self.metadata_state();
        (state.epoch == epoch).then_some(state)
    }

    pub(crate) fn close_metadata(&self, epoch: u64) {
        if let Some(mut state) = self.metadata_for(epoch) {
            state.clear(self, "iap2_close");
        }
    }

    pub(crate) fn record_metadata(&self, phone: u64) {
        let mut state = self.metadata_state();
        if state.phone.is_some_and(|old| old != phone) {
            state.clear(self, "record_replaced");
        }
        state.phone = Some(phone);
    }

    pub(crate) fn release_metadata(&self, phone: u64) {
        let mut state = self.metadata_state();
        if state.phone == Some(phone) {
            state.clear(self, "phone_released");
            state.phone = None;
        }
    }

    pub(crate) fn start_metadata(&self) {
        let mut state = self.metadata_state();
        state.drop_navigation(self, "session_replaced");
        state.navigation = self.session().map(|session| Navigation {
            session,
            pending: Default::default(),
        });
    }

    pub(crate) fn drive_metadata(&self) -> AppResult<()> {
        let mut state = self.metadata_state();
        if let Some(event) = state.adapter.expire(Instant::now()) {
            let reason = match event {
                HostNavigation::RouteEnded(_) => "stale_route",
                HostNavigation::TurnHidden(_) => "empty_list_timeout",
                _ => unreachable!("expiry can only end a route or hide a turn"),
            };
            state.navigation(self, event, reason);
        } else {
            state.flush_navigation(self);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/phone_metadata.rs"]
mod tests;

#[cfg(test)]
mod lyric_filter_tests {
    use super::*;
    use catplay_csm::msg::NowPlayingUpdateMediaItemAttributes;

    fn title_update(pid: u64, title: &str) -> NowPlayingUpdate {
        NowPlayingUpdate {
            media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                media_item_persistent_identifier: Some(pid),
                media_item_title: Some(title.into()),
                ..Default::default()
            }),
            playback_attributes: None,
        }
    }

    #[test]
    fn credits_filter_skips_roles_without_false_positives_and_toggles_live() {
        for line in [
            "作词: Christina Perri/David hodges",
            "作曲：周杰伦",
            "编曲 : 张佳添",
            "制作人: Alexandra Patsavas",
            "Lyrics: John Doe",
            "Produced by Max Martin",
        ] {
            assert!(is_credits_line(line), "expected credits line: {line}");
        }
        for line in ["鼓楼", "吉他手", "盛夏的果实", "A Thousand Years", ""] {
            assert!(!is_credits_line(line), "unexpected credits match: {line}");
        }

        let mut state = NativeNowPlayingState::with_filter_credits(true);
        // No previous real lyric yet -> keep credits line so card is not blank.
        let s = state.update_from_csm(&title_update(1, "作词: A")).unwrap();
        assert_eq!(s.title.as_deref(), Some("作词: A"));

        let s = state.update_from_csm(&title_update(1, "也许放弃 才能靠近你")).unwrap();
        assert_eq!(s.title.as_deref(), Some("也许放弃 才能靠近你"));

        // Credits line now holds the previous real lyric.
        assert!(state.update_from_csm(&title_update(1, "编曲 : 张佳添")).is_none());
        assert_eq!(state.snapshot().title.as_deref(), Some("也许放弃 才能靠近你"));

        // Turning the switch off immediately exposes the raw title.
        let s = state.set_filter_credits(false).unwrap();
        assert_eq!(s.title.as_deref(), Some("编曲 : 张佳添"));
        // Turning it back on holds the previous real lyric again.
        let s = state.set_filter_credits(true).unwrap();
        assert_eq!(s.title.as_deref(), Some("也许放弃 才能靠近你"));

        // PID change clears held real lyric.
        let s = state.update_from_csm(&title_update(2, "作曲: B")).unwrap();
        assert_eq!(s.title.as_deref(), Some("作曲: B"));
    }
}
