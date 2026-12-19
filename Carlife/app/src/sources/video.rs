//! The connection UI and both phone sources share the same MD video outlet.
use super::{CONNECT, CarManager, VideoSource};
use crate::connection_ui::UiState;
use bytes::Bytes;
use catplay_carplay::carplay_rx::sink::AirPlayServerShared;
use openlife_md::VideoAdmission;
use std::{sync::atomic::Ordering, time::Instant};

impl CarManager {
    pub(crate) fn video_activity(&self, active: bool) {
        let mut source = self.video_source();
        if self.0.video_enabled.swap(active, Ordering::AcqRel) == active {
            return;
        }
        if !active {
            self.0.input.retire();
        } else if source.owner.is_some()
            && let Some(s) = &mut source.selection
            && s.deadline.is_some()
        {
            // A phone that reached RECORD while the HU was paused still needs time for its first IDR.
            s.deadline = Some(Instant::now() + CONNECT);
        }
        let voice_held = source.voice_held;
        if let Some(android) = &mut source.android {
            if active {
                android.input.resume();
                android.waiting = Some(Instant::now());
                self.0.idr_requested.store(true, Ordering::Release);
            } else {
                android.input.pause(voice_held);
                android.waiting = None;
                source.stream = None;
                self.retire_phone_video(&mut source);
            }
        }
    }
    pub(crate) fn phone_projection_active(&self) -> bool {
        let source = self.video_source();
        source.phone_ready() && self.0.video_enabled.load(Ordering::Acquire)
    }
    pub(crate) fn retire_phone_video(&self, source: &mut VideoSource) {
        self.0.idr_requested.store(false, Ordering::Release);
        self.sink().stream(false);
        if source.screen_open() {
            self.sink().stream(true);
        }
        self.0.input.retire();
        source.suppress_touch |= std::mem::take(&mut source.touch_held);
        source.suppress_voice_release |= std::mem::take(&mut source.voice_held);
        source.has_idr = false;
    }
    pub(crate) fn request_idr(&self, shared: &AirPlayServerShared) {
        let source = self.video_source();
        if !self.0.video_enabled.load(Ordering::Acquire) {
            return;
        }
        if let Some(android) = &source.android {
            android.input.keyframe();
            return;
        }
        if source.screen_open()
            && source.owner.is_some()
            && source.receiver == source.owner
            && let Some(phone) = shared.borrow()
        {
            phone.request_keyframe();
        }
    }
    pub(crate) fn ui_video(&self, bytes: Bytes, timestamp_ms: u32) {
        let source = self.video_source();
        if source.screen_open() || !self.0.video_enabled.load(Ordering::Acquire) {
            return;
        }
        self.video(bytes, timestamp_ms, true);
        if source.android.is_some() {
            self.0.idr_requested.store(true, Ordering::Release);
        }
    }
    pub(crate) fn ui_state(&self) -> UiState {
        let source = self.video_source();
        if source.screen_open() {
            return UiState::Hidden;
        }
        if let Some(prompt) = self.pairing().prompt() {
            return UiState::Pairing {
                device: prompt.device,
                pin: prompt.pin,
            };
        }
        if source.android.is_some() {
            return UiState::Connecting {
                device: "CarLife".into(),
                ticks: 0,
            };
        }
        if source.owner.is_some() {
            return UiState::Connecting {
                device: "CarPlay".into(),
                ticks: 0,
            };
        }
        UiState::WaitingForConnection
    }
    pub(crate) fn video(&self, bytes: Bytes, timestamp_ms: u32, idr: bool) -> bool {
        self.submit_picture(bytes.to_vec(), bytes.len(), timestamp_ms, idr)
    }
    pub(crate) fn submit_picture(&self, data: Vec<u8>, length: usize, timestamp_ms: u32, idr: bool) -> bool {
        if self.sink().submit_video(data, idr) == VideoAdmission::Queued {
            if idr {
                self.0.idr_requested.store(false, Ordering::Release);
            }
            self.0.video_frames.fetch_add(1, Ordering::Relaxed);
            self.0
                .video_bytes
                .fetch_add(length as u64, Ordering::Relaxed);
            true
        } else {
            log::debug!("OpenLife video rejected bytes={length} timestamp_ms={timestamp_ms}");
            self.0.video_rejected.fetch_add(1, Ordering::Relaxed);
            self.0.idr_requested.store(true, Ordering::Release);
            false
        }
    }
}
