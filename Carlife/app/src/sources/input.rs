//! Route each gesture to the source that owned its first contact.
use super::{CarManager, VideoSource};
use crate::proxy_rpc::car_to_iphone::Event;
use catplay_carplay::carplay_rx::sink::AirPlayServerShared;
use openlife_md::{Contact, PanelInput, TouchPhase as Phase};
use std::sync::atomic::Ordering;

impl CarManager {
    pub(crate) fn route_input(&self, shared: &AirPlayServerShared, input: PanelInput) {
        let mut source = self.video_source();
        if let PanelInput::VoiceKey(active) = input {
            if !active && std::mem::take(&mut source.suppress_voice_release) {
                return;
            }
            source.suppress_voice_release = active && !source.phone_ready();
            source.voice_held = active && source.phone_ready();
        }
        // CarPlay keeps steering-wheel controls while the HU display is paused.
        match input {
            PanelInput::Touch(touch) => self.route_touch(shared, &mut source, touch.contacts()),
            _ if !source.phone_ready() => {}
            PanelInput::VoiceKey(active) => match &source.android {
                Some(android) => android.input.voice(active),
                None => self.carplay_input(shared, Event::VoiceKey { active }),
            },
            PanelInput::Command(code) => match &source.android {
                Some(android) => android.input.key(code),
                None => self.carplay_input(shared, Event::Key { code }),
            },
        }
    }
    pub(crate) fn route_touch(&self, shared: &AirPlayServerShared, source: &mut VideoSource, contacts: &[Contact]) {
        let pressed = contacts.iter().any(|point| point.pressed());
        if !source.phone_ready()
            || !self.0.video_enabled.load(Ordering::Acquire)
            || (source.suppress_touch && !contacts.iter().all(|point| point.phase == Phase::Down))
        {
            source.suppress_touch = pressed;
            return;
        }
        source.suppress_touch = false;
        source.touch_held = pressed;
        if let Some(android) = &mut source.android {
            android.input.touch(contacts);
        } else {
            self.carplay_input(shared, Event::Touch(contacts.to_vec()));
        }
    }
}
