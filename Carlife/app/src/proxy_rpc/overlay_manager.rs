//! CarPlay screen ownership and input delivery to the selected iPhone.
use super::{car_manager::CarManager, car_to_iphone::Event};
use crate::sources::Mode;
use bytes::Bytes;
use catplay_carplay::carplay_rx::sink::AirPlayServerShared;
use std::sync::atomic::Ordering;

impl CarManager {
    pub fn phone_screen_started(&self, owner: u64, stream: u64) {
        let mut source = self.video_source();
        // 0x5e/cp2cl c7a26e2b9c6f639b28f460cd1c6271b549d1b6f5:
        // pump_video's ScreenActive stops guide production at TCP open (guide.rs,
        // sink.rs, carlife-md/outlet.rs). OpenLife drops queued UI on source changes.
        if source.receiver == Some(owner) && source.stream != Some(stream) {
            source.stream = Some(stream);
            self.retire_phone_video(&mut source);
        }
    }
    pub fn phone_screen_stopped(&self, owner: u64, stream: u64) {
        let mut source = self.video_source();
        if source.receiver == Some(owner) && source.stream == Some(stream) {
            source.stream = None;
            self.retire_phone_video(&mut source);
        }
    }
    pub fn phone_video(&self, owner: u64, stream: u64, bytes: Bytes, timestamp_ms: u32, idr: bool) {
        let mut source = self.video_source();
        if source.owner != Some(owner)
            || source.receiver != Some(owner)
            || source.stream != Some(stream)
            || !self.0.video_enabled.load(Ordering::Acquire)
        {
            return;
        }
        if !source.phone_ready() || self.0.idr_requested.load(Ordering::Acquire) {
            if !idr {
                self.0.idr_requested.store(true, Ordering::Release);
                return;
            }
        }
        if self.video(bytes, timestamp_ms, idr) && idr {
            source.accepted_idr(Mode::Carplay);
        }
    }
    pub(crate) fn carplay_input(&self, shared: &AirPlayServerShared, event: Event) {
        if let Some(phone) = shared.borrow() {
            self.0.input.push(phone, event);
        } else {
            self.0.input.retire();
            log::warn!("CarLife input has no active CarPlay session");
        }
    }
}
