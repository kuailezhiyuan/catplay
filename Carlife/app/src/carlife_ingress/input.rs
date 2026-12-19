//! Translate panel input to OpenLife HU commands for one Android session.
use super::AttemptState;
use crate::AppResult;
use openlife_hu::Command;
use openlife_md::{Command as Key, Contact, InputEvent, PackedTouch, Pointer, TouchPhase, input::*, service::HU_VIDEO_ENCODER_RESET};
use tokio::sync::{mpsc, watch};

pub(crate) struct Controls {
    commands: mpsc::Sender<Command>,
    state: watch::Sender<AttemptState>,
    pointers: Vec<Pointer>,
}

impl Controls {
    pub(crate) fn new(commands: mpsc::Sender<Command>, state: watch::Sender<AttemptState>, active: bool) -> AppResult<Self> {
        if !active {
            commands.try_send(Command::Pause)?;
        }
        Ok(Self {
            commands,
            state,
            pointers: Vec::new(),
        })
    }
    pub(crate) fn pause(&mut self, voice_held: bool) {
        self.cancel_touch();
        if voice_held {
            self.voice(false);
        }
        self.send(Command::Pause);
    }
    pub(crate) fn resume(&self) {
        self.send(Command::Resume);
    }
    fn send(&self, command: Command) {
        if let Err(error) = self.commands.try_send(command) {
            log::error!("CarLife HU command queue failed, ending projection: {error}");
            self.state.send_replace(AttemptState::Stopping);
        }
    }
    pub(crate) fn keyframe(&self) {
        self.send(Command::Raw {
            service_type: HU_VIDEO_ENCODER_RESET,
            body: Vec::new(),
        });
    }
    fn cancel_touch(&mut self) {
        if !self.pointers.is_empty() {
            let points = std::mem::take(&mut self.pointers);
            self.packed(3, points);
        }
    }
    fn packed(&self, action: u32, points: Vec<Pointer>) {
        if let Some(packet) = PackedTouch::new(action, points) {
            self.send(Command::Input(InputEvent::Packed(packet)));
        } else {
            log::error!("CarLife invalid pointer transition {action:#x}, closing phone session");
            self.state.send_replace(AttemptState::Stopping);
        }
    }
    pub(crate) fn touch(&mut self, contacts: &[Contact]) {
        if contacts.iter().all(|p| p.phase == TouchPhase::Down) && !self.pointers.is_empty() {
            self.cancel_touch();
        }
        if contacts.iter().any(|p| p.phase == TouchPhase::Cancel) {
            self.cancel_touch();
            return;
        }
        // A panel report includes lifted contacts. Android expects one edge
        // per packet with its index in the current array (not the pointer ID).
        for p in &mut self.pointers {
            if let Some(c) = contacts.iter().find(|c| c.id == p.id) {
                (p.x, p.y) = (c.x, c.y);
            }
        }
        let mut moved = true;
        for c in contacts {
            match c.phase {
                TouchPhase::Down => {
                    let i = self.pointers.len();
                    self.pointers.push(Pointer { id: c.id, x: c.x, y: c.y });
                    self.packed(if i == 0 { 0 } else { 5 | (i as u32) << 8 }, self.pointers.clone());
                }
                TouchPhase::Up => {
                    let Some(i) = self.pointers.iter().position(|p| p.id == c.id) else {
                        continue;
                    };
                    self.packed(
                        if self.pointers.len() == 1 { 1 } else { 6 | (i as u32) << 8 },
                        self.pointers.clone(),
                    );
                    self.pointers.remove(i);
                }
                _ => continue,
            }
            moved = false;
        }
        if moved && !self.pointers.is_empty() {
            self.packed(2, self.pointers.clone());
        }
    }
    pub(crate) fn voice(&self, active: bool) {
        // OpenLife debounces presses. Some HUs never report a release.
        self.send(Command::Input(InputEvent::Key(if active { KEY_VR_START } else { KEY_VR_STOP })));
    }
    pub(crate) fn key(&self, code: Key) {
        let key = match code {
            Key::Play => KEY_MEDIA_START,
            Key::Pause => KEY_MEDIA_STOP,
            Key::Prev => KEY_SEEK_SUB,
            Key::Next => KEY_SEEK_ADD,
            Key::Home => KEY_HOME,
            Key::Back => KEY_BACK,
            Key::Select => KEY_OK,
            Key::Left => KEY_MOVE_LEFT,
            Key::Right => KEY_MOVE_RIGHT,
            Key::Up => KEY_MOVE_UP,
            Key::Down => KEY_MOVE_DOWN,
            Key::Siri => KEY_VR_START,
            Key::Wheel(n) if n > 0 => KEY_SELECTOR_NEXT,
            Key::Wheel(_) => KEY_SELECTOR_PREVIOUS,
            Key::Telephony(openlife_md::press::PHONE_HOOK_SWITCH) => KEY_PHONE_CALL,
            Key::Telephony(openlife_md::press::PHONE_DROP) => KEY_PHONE_END,
            Key::Telephony(openlife_md::press::PHONE_MUTE) => KEY_MUTE,
            other => {
                log::warn!("Unsupported CarLife panel command {other:?}");
                return;
            }
        };
        self.send(Command::Input(InputEvent::Key(key)));
    }
}
