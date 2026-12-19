use super::*;
use crate::carlife_ingress::Controls;
use bytes::Bytes;
use openlife_hu::Command;
use tokio::sync::mpsc;

pub(super) struct Projection {
    pub link: CarManager,
    pub id: u64,
}

pub(super) struct Android {
    pub(super) input: Controls,
    pub(super) waiting: Option<Instant>,
}

impl VideoSource {
    pub(super) fn stop_android(&mut self, link: &CarManager) {
        if self.android.take().is_some() {
            self.stream = None;
            link.retire_phone_video(self);
        }
    }
}

impl bridge::Projection for Projection {
    fn acquired(&self, commands: mpsc::Sender<Command>) -> AppResult<()> {
        let mut source = self.link.video_source();
        let attempt = source
            .attempt(self.id)
            .ok_or("CarLife takeover superseded")?;
        let active = self.link.0.video_enabled.load(Ordering::Acquire);
        source.android = Some(Android {
            input: Controls::new(commands, attempt.state.clone(), active)?,
            waiting: active.then(Instant::now),
        });
        self.link.0.idr_requested.store(active, Ordering::Release);
        self.link
            .timeline("app", "source.acquired", || json!({"session":self.id}));
        Ok(())
    }

    fn video_sink(&self) -> impl FnMut(u32, Vec<u8>) + Send {
        // Each HU owns its headers, including SPS/PPS sent before Native is ready.
        let mut headers = crate::avc::ParameterSets::default();
        move |timestamp_ms, data| {
            let (bytes, idr) = match headers.prepare(Bytes::from(data)) {
                Ok(Some(frame)) => frame,
                Ok(None) => return,
                Err(error) => {
                    log::warn!("CarLife session {} H.264 AU at {timestamp_ms} ms: {error:?}", self.id);
                    let source = self.link.video_source();
                    if source.attempt(self.id).is_some() {
                        self.link.0.idr_requested.store(true, Ordering::Release);
                    }
                    return;
                }
            };
            let timed = crate::carlife_output::video_time::timed_picture(&bytes, timestamp_ms);
            self.submit(timed, bytes.len(), timestamp_ms, idr);
        }
    }

    fn stopped(&self) {
        let mut source = self.link.video_source();
        if let Some(r) = source.selection.as_ref().and_then(|s| s.running.as_ref())
            && r.id == self.id
        {
            // The phone is gone even while MD is still writing the reset.
            if *r.state.borrow() == AttemptState::Running {
                r.state.send_replace(AttemptState::Stopping);
            }
            source.stop_android(&self.link);
        }
    }
}

impl Projection {
    fn submit(&self, timed: Vec<u8>, length: usize, timestamp_ms: u32, idr: bool) {
        // A switch or pause can win while the AU is being prepared.
        let mut source = self.link.video_source();
        if source.attempt(self.id).is_none() || source.android.is_none() || !self.link.0.video_enabled.load(Ordering::Acquire) {
            return;
        }
        let first = !source.phone_ready();
        if !idr && (first || self.link.0.idr_requested.load(Ordering::Acquire)) {
            return;
        }
        if first {
            self.link.sink().stream(true);
        }
        if !self.link.submit_picture(timed, length, timestamp_ms, idr) {
            if first {
                self.link.sink().stream(false);
            }
            return;
        }
        if idr {
            let android = source.android.as_mut().unwrap();
            android.waiting = None;

            source.stream = Some(self.id);
            source.accepted_idr(Mode::Carlife);
        }
    }
}
