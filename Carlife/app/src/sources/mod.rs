//! Source changes are serialized with video admission. Only the MD driver's
//! event loop starts a phone, and it keeps polling MD through Native release.
mod discovery;
mod input;
mod preferences;
mod projection;
mod video;

use crate::carlife_ingress::{AttemptState, bridge};
use crate::{AppResult, monitor::Monitor, proxy_rpc::car_manager::CarManager, storage, web::SourceRequest};
use catplay_carplay::{carplay_rx::sink::AirPlayServerShared, rtsp_frame::RtspError};
use openlife_md::{NativeError, VideoEncoderInfo};
pub(crate) use preferences::Preferences;
use projection::Android;
use serde_json::json;
use std::{
    net::Ipv4Addr,
    pin::Pin,
    sync::{MutexGuard, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio::sync::watch;

#[derive(Default)]
pub(crate) struct VideoSource {
    selection: Option<Selection>,
    android: Option<Android>,
    touch_held: bool,
    voice_held: bool,
    suppress_voice_release: bool,
    pub owner: Option<u64>,
    // Initial SETUP selects the receiver before RECORD selects the input owner.
    pub receiver: Option<u64>,
    pub stream: Option<u64>,
    has_idr: bool,
    suppress_touch: bool,
}
impl VideoSource {
    pub fn phone_ready(&self) -> bool {
        self.has_idr
    }
    pub fn screen_open(&self) -> bool {
        self.stream.is_some()
    }
}

const CONNECT: Duration = Duration::from_secs(45);
const RECONNECT: Duration = Duration::from_secs(20);
const FIRST_FRAME: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    Carplay,
    Carlife,
}

#[derive(PartialEq, Eq, Debug)]
enum Target {
    Standby,
    Carplay,
    Android { ip: Ipv4Addr, candidate: Option<String> },
}
impl Target {
    fn name(&self) -> &'static str {
        match self {
            Self::Standby => "standby",
            Self::Carplay => "carplay",
            Self::Android { .. } => "carlife",
        }
    }
}
struct Attempt {
    id: u64,
    state: watch::Sender<AttemptState>,
    projected: bool,
}

struct Selection {
    paired: bool,
    target: Target,
    candidates: Vec<discovery::Candidate>,
    finding: Option<Instant>,
    deadline: Option<Instant>,
    carplay_floor: Option<u64>,
    closing: bool,
    running: Option<Attempt>,
    canvas: Option<VideoEncoderInfo>,
    error: Option<String>,
    save: watch::Sender<Option<Mode>>,
}

impl Selection {
    fn start(&mut self, now: Instant) {
        match (*self.save.borrow()).or(self.paired.then_some(Mode::Carplay)) {
            Some(Mode::Carplay) => {
                self.target = Target::Carplay;
                self.deadline = Some(now + CONNECT);
            }
            Some(Mode::Carlife) => self.finding = Some(now + CONNECT),
            None => {}
        }
    }

    fn switching(&self) -> bool {
        self.closing
            || self
                .running
                .as_ref()
                .is_some_and(|r| *r.state.borrow() != AttemptState::Running)
    }

    fn status(&self, source: &VideoSource, online: bool, active: bool) -> serde_json::Value {
        let android = source.android.is_some();
        let connected = android || source.owner.is_some();
        let current = if android && self.running.as_ref().is_some_and(|r| r.projected) {
            "carlife"
        } else if source.owner.is_some() && source.phone_ready() {
            "carplay"
        } else {
            "standby"
        };
        let phase = if !online {
            "offline"
        } else if self.switching() {
            "switching"
        } else if self.finding.is_some() {
            "discovery"
        } else if !active && connected {
            "paused"
        } else if source.phone_ready() {
            "streaming"
        } else if connected {
            "video"
        } else if self.target != Target::Standby {
            "connecting"
        } else {
            "standby"
        };
        json!({
            "passthrough": android,
            "target": if self.finding.is_some() { "carlife" } else { self.target.name() },
            "current": current,
            "phase": phase,
            "error": self.error,
            "candidates": self.active_candidates(Instant::now()).collect::<Vec<_>>(),
        })
    }
}

impl VideoSource {
    pub(crate) fn check_diagnostics(&self) -> Result<(), &'static str> {
        let Some(s) = &self.selection else { return Ok(()) };
        if s.switching() {
            return Err("正在切换投屏源，请稍后重试");
        }
        if s.running.is_some() || matches!(s.target, Target::Android { .. }) {
            return Err("无线 CarLife 正在使用车机，请先返回选源页");
        }
        Ok(())
    }
    pub(crate) fn allows(&self, phone: u64) -> bool {
        self.selection
            .as_ref()
            .is_none_or(|s| s.carplay_floor.is_some_and(|floor| phone > floor))
    }
    fn attempt(&self, id: u64) -> Option<&Attempt> {
        self.selection
            .as_ref()?
            .running
            .as_ref()
            .filter(|r| r.id == id && *r.state.borrow() == AttemptState::Running)
    }
    pub(crate) fn accepted_idr(&mut self, mode: Mode) {
        self.has_idr = true;
        let Some(s) = &mut self.selection else { return };
        if let Some(r) = &mut s.running {
            r.projected = true;
        }
        if s.deadline.take().is_some() {
            s.error = None;
        }
        if *s.save.borrow() != Some(mode) {
            s.save.send_replace(Some(mode));
        }
    }
    pub(crate) fn carplay_lost(&mut self, link: &CarManager, owner: u64) {
        if let Some(s) = &mut self.selection
            && let Some(floor) = &mut s.carplay_floor
        {
            *floor = (*floor).max(owner);
            if s.finding.is_some() {
                // The old source was retained only while it was usable.
                s.target = Target::Standby;
                s.deadline = None;
                self.revoke(link);
            } else if s.deadline.is_none() {
                s.deadline = Some(Instant::now() + RECONNECT);
                s.error = Some("CarPlay 已断开，正在等待重连".into());
            }
        }
    }

    fn revoke(&mut self, link: &CarManager) {
        let s = self.selection.as_mut().unwrap();
        if let Some(attempt) = &s.running {
            attempt.state.send_replace(AttemptState::Superseded);
        }
        s.closing |= link
            .0
            .diagnostic_navigation_until_ms
            .load(Ordering::Acquire)
            != 0;
        if s.carplay_floor.take().is_some() {
            s.closing = true;
            if let Some(owner) = self.owner.take() {
                link.release_metadata(owner);
            }
            if let Some(phone) = self.receiver.take() {
                link.release_metadata(phone);
            }
            self.stream = None;
            link.retire_phone_video(self);
        }
        self.stop_android(link);
    }

    pub(crate) fn disconnected(&mut self, link: &CarManager) {
        if let Some(s) = &mut self.selection {
            s.canvas = None;
            self.clear_selection(link);
            // Unlike a factory reset, losing the HU invalidates its whole attempt.
            self.selection.as_mut().unwrap().running = None;
        }
        self.has_idr = false;
        self.suppress_touch = false;
        self.suppress_voice_release = false;
    }

    fn clear_selection(&mut self, link: &CarManager) {
        let s = self.selection.as_mut().unwrap();
        s.candidates.clear();
        s.finding = None;
        s.deadline = None;
        s.target = Target::Standby;
        s.error = None;
        if self.owner.is_some() {
            link.switch_phone_audio(None);
        }
        self.revoke(link);
    }
}

pub(crate) type Relay = Pin<Box<dyn Future<Output = AppResult<()>> + Send>>;
impl CarManager {
    pub(crate) fn video_source(&self) -> MutexGuard<'_, VideoSource> {
        self.0
            .video_source
            .lock()
            .expect("video source mutex poisoned")
    }

    pub(crate) fn install_sources(&self, paired: bool) -> AppResult<watch::Receiver<Option<Mode>>> {
        let path = self.config().persist_dir.join("projection-source");
        let last = storage::read_if_exists(&path, false, 64)?
            .map(|bytes| serde_json::from_slice(&bytes))
            .transpose()?;
        let (save, rx) = watch::channel(last);
        self.video_source().selection = Some(Selection {
            paired,
            save,
            target: Target::Standby,
            candidates: Vec::new(),
            finding: None,
            deadline: None,
            carplay_floor: None,
            closing: false,
            running: None,
            canvas: None,
            error: None,
        });
        Ok(rx)
    }

    pub(crate) fn close_sources(&self) {
        self.video_source().selection.take();
    }

    pub(crate) fn sources_online(&self) {
        // Web must not observe an online HU before its startup choice is applied.
        let mut source = self.video_source();
        if let Some(s) = &mut source.selection {
            s.start(Instant::now());
        }
        self.0.ready.store(true, Ordering::Release);
    }

    pub(crate) fn canvas(&self, width: u32, height: u32, fps: u32) {
        if let Some(s) = &mut self.video_source().selection {
            s.canvas = Some(VideoEncoderInfo {
                width: width as i32,
                height: height as i32,
                frame_rate: fps as i32,
            });
        }
    }

    pub(crate) fn invites(&self) -> bool {
        self.ready()
            && self
                .video_source()
                .selection
                .as_ref()
                .is_some_and(|s| s.carplay_floor.is_some())
    }

    pub(crate) fn diagnostics_allowed(&self) -> bool {
        self.video_source().check_diagnostics().is_ok()
    }

    pub(crate) fn choose(&self, request: SourceRequest) -> AppResult<()> {
        use SourceRequest::*;
        let mut source = self.video_source();
        if !self.ready() {
            return Err("请先连接车机".into());
        }
        let projected = source.phone_ready();
        let s = source
            .selection
            .as_mut()
            .expect("Web starts after source setup");
        let now = Instant::now();
        let target = match request {
            Discover {} => {
                // Keep an already usable iPhone until confirmation, but a
                // pending automatic reconnect must not overtake this choice.
                let stop_paging = s.target == Target::Carplay && !projected;
                if stop_paging {
                    self.relinquish_audio()?;
                    s.target = Target::Standby;
                    s.deadline = None;
                }
                s.finding = Some(now + CONNECT);
                s.error = None;
                if stop_paging {
                    source.revoke(self);
                }
                return Ok(());
            }
            Cancel {} => {
                s.finding = None;
                return Ok(());
            }
            Connect { ip } if discovery::on_ap(ip) => Target::Android { ip, candidate: None },
            Connect { .. } => return Err("请输入盒子热点内的手机 IPv4 地址".into()),
            Confirm { candidate } => Target::Android {
                ip: s.confirm(&candidate, now)?,
                candidate: Some(candidate),
            },
            Standby {} => Target::Standby,
            Carplay {} => Target::Carplay,
        };
        // Reconfirming a live or already queued candidate is idempotent.
        // A failed attempt draining its Native reset can be retried immediately.
        let retry = s
            .running
            .as_ref()
            .is_some_and(|r| *r.state.borrow() == AttemptState::Stopping);
        if target == s.target && !retry && !matches!(target, Target::Android { candidate: None, .. }) {
            if target == Target::Carplay && s.deadline.is_some() {
                s.deadline = Some(now + CONNECT);
            }
            s.finding = None;
            s.error = None;
            return Ok(());
        }
        self.relinquish_audio()?;
        s.finding = None;
        s.deadline = matches!(target, Target::Android { .. }).then_some(now + CONNECT);
        s.target = target;
        s.error = None;
        self.timeline("web", "source.select", || json!({"target":s.target.name()}));
        source.revoke(self);
        Ok(())
    }

    pub(crate) fn source_status(&self) -> Option<serde_json::Value> {
        let source = self.video_source();
        source
            .selection
            .as_ref()
            .map(|s| s.status(&source, self.ready(), self.0.video_enabled.load(Ordering::Acquire)))
    }

    pub(crate) fn drive_source(&self, shared: &AirPlayServerShared, monitor: &Monitor, now: Instant, relay: &mut Option<Relay>) {
        let mut source = self.video_source();
        let has_owner = source.owner.is_some();
        let Some(s) = &mut source.selection else { return };
        if s.finding.is_some_and(|t| now >= t) {
            s.finding = None;
            s.error = Some("查找安卓手机超时，请确认手机已加入热点".into());
        }
        if s.closing {
            if let Some(phone) = shared.borrow() {
                phone.close(RtspError::UserClosing);
                return;
            }
            if self.ready()
                && (!self.audio_released()
                    || !self.metadata_released()
                    || self
                        .0
                        .diagnostic_navigation_until_ms
                        .load(Ordering::Acquire)
                        != 0)
            {
                return;
            }
            s.closing = false;
        }
        if !self.ready() {
            return;
        }
        let carplay_paused = has_owner && !self.0.video_enabled.load(Ordering::Acquire);
        if !carplay_paused && s.deadline.is_some_and(|t| now >= t) {
            if let Err(error) = self.relinquish_audio() {
                log::info!("defer CarPlay connection timeout: {error:#?}");
                s.deadline = Some(now + RECONNECT);
                return;
            }
            s.target = Target::Standby;
            s.deadline = None;
            s.error = Some("手机连接超时，请重新选择".into());
            source.revoke(self);
            return;
        }
        if relay.is_some() {
            if source
                .android
                .as_ref()
                .and_then(|a| a.waiting)
                .is_some_and(|t| now.duration_since(t) >= FIRST_FRAME)
            {
                let s = source.selection.as_mut().unwrap();
                s.error = Some("等待安卓视频关键帧超时".into());
                s.target = Target::Standby;
                source.revoke(self);
            }
            return;
        }
        match s.target {
            Target::Standby => {}
            Target::Carplay if s.carplay_floor.is_none() => {
                s.carplay_floor = Some(monitor.audio_id());
                s.deadline.get_or_insert(now + CONNECT);
                self.restore_metadata();
            }
            Target::Carplay => {}
            Target::Android { ip, .. } => {
                let Some(canvas) = s.canvas else { return };
                let (state, rx) = watch::channel(AttemptState::Running);
                let id = monitor.audio_id();
                s.deadline = None;
                s.running = Some(Attempt {
                    id,
                    state,
                    projected: false,
                });
                let handle = self.session().expect("online car has session");
                self.timeline("app", "source.connect", || json!({"session":id}));
                *relay = Some(Box::pin(bridge::run(
                    id,
                    ip,
                    handle,
                    canvas,
                    projection::Projection { link: self.clone(), id },
                    rx,
                )));
            }
        }
    }

    pub(crate) fn relay_ended(&self, result: AppResult<()>) -> AppResult<()> {
        let mut source = self.video_source();
        let s = source.selection.as_mut().unwrap();
        let Some(r) = s.running.take() else {
            if let Err(error) = result {
                log::warn!("CarLife relay stopped after HU disconnect: {error:#?}");
            }
            return Ok(());
        };
        let superseded = *r.state.borrow() == AttemptState::Superseded;
        self.timeline("app", "source.released", || json!({"session":r.id,"success":result.is_ok()}));
        if let Err(error) = &result {
            log::warn!("CarLife session {} ended: {error:#?}", r.id);
            if matches!(
                error.downcast_ref::<NativeError>(),
                Some(NativeError::Closed | NativeError::RecoveryFailed)
            ) {
                s.error = Some("车机会话已结束，正在重连".into());
                return result;
            }
        }
        if superseded {
            return Ok(());
        }
        s.error = Some(match result {
            Ok(()) => "安卓指令队列不可用，连接已结束".into(),
            Err(error) => format!("CarLife 连接结束，{}", error.to_string().chars().take(160).collect::<String>()),
        });
        s.target = Target::Standby;
        if r.projected {
            s.finding = Some(Instant::now() + RECONNECT);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/source.rs"]
mod tests;
