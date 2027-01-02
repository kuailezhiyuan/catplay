use super::{CarManager, Deadline, Duration, Ordering, POLL, mpsc, sleep, timeout};
use crate::{
    AppResult,
    web::{HUD_ARROWS, HudMode, HudRequest},
};
use openlife_md::{HostCommand, HostNavigation, NextTurn, RouteId, TurnDetail, wire::AssistantGuide};
use serde_json::json;

pub(crate) const TEST_ROUTE: RouteId = RouteId(u64::MAX);
const ROADS: [&str; 10] = [
    "大福路",
    "中山路",
    "左转进入黄台南路高架桥",
    "进入 黄台南路高架桥",
    "黄台南路高架桥",
    "一二三四五六七八九十甲乙",
    "123456789ABCDE",
    "·●●· 大福路",
    "←[↑][↑]→",
    "中山路 18:30",
];
const TIMES: [i32; 4] = [15, 10, 5, 0];

pub(crate) struct DiagnosticHud {
    pub(super) due: Deadline,
    request: HudRequest,
    guide_tx: Option<mpsc::Sender<AssistantGuide>>,
    step: usize,
}

impl DiagnosticHud {
    fn guide(&self, action: i32, remaining_distance: i32) -> AssistantGuide {
        AssistantGuide {
            action,
            assistant_type: self.request.assistant_type.unwrap_or(1).into(),
            traffic_sign_type: self.request.traffic_sign_type.unwrap_or(0).into(),
            total_distance: 300,
            remaining_distance,
            camera_speed: self.request.camera_speed.unwrap_or(60).into(),
        }
    }

    // Only a turn test owns a navigation route. An independent guide must
    // withdraw its own card without sending NAVI_IDLE to the phone route.
    pub(crate) fn hide_guide(&self) -> AppResult<bool> {
        let Some(tx) = &self.guide_tx else { return Ok(false) };
        tx.try_send(self.guide(3, 0))?;
        Ok(true)
    }

    fn end(&self, link: &CarManager) -> AppResult<()> {
        if !self.hide_guide()? {
            link.send_command(HostCommand::Navigation(HostNavigation::RouteEnded(TEST_ROUTE)))?;
        }
        Ok(())
    }

    fn turn(&self) -> NextTurn {
        let mut turn = NextTurn {
            action: if self.step == 0 { 1 } else { 2 },
            next_turn: self.request.next_turn.unwrap_or(7).into(),
            road_name: "HUD test".into(),
            total_distance: 500,
            remaining_distance: 300,
            detail: TurnDetail::TimeSeconds(0),
        };
        match self.request.mode {
            HudMode::Turn => {}
            HudMode::Icon => turn.detail = TurnDetail::Icon(include_bytes!("../hud-star.png").to_vec()),
            HudMode::Distance => {
                turn.total_distance = 1000;
                turn.remaining_distance = 1000 - self.step as i32 * 100;
            }
            HudMode::Arrows => {
                turn.next_turn = HUD_ARROWS[self.step].into();
                turn.road_name = format!("转向 {}", turn.next_turn);
            }
            HudMode::Road => turn.road_name = ROADS[self.step].into(),
            HudMode::Time => turn.detail = TurnDetail::TimeSeconds(TIMES[self.step]),
            HudMode::Assistant | HudMode::Stop => unreachable!(),
        }
        turn
    }

    // Return true once the hide has been queued. Advance only after admission.
    fn advance(&mut self, link: &CarManager) -> AppResult<bool> {
        let (count, seconds) = match self.request.mode {
            HudMode::Distance => (11, 1),
            HudMode::Arrows => (HUD_ARROWS.len(), 3),
            HudMode::Road => (ROADS.len(), 4),
            HudMode::Time => (TIMES.len(), 2),
            HudMode::Assistant => (4, 2),
            HudMode::Turn | HudMode::Icon => (1, 5),
            HudMode::Stop => unreachable!(),
        };
        if self.step == count {
            self.end(link)?;
            return Ok(true);
        }
        if let Some(tx) = &self.guide_tx {
            tx.try_send(self.guide(if self.step == 0 { 1 } else { 2 }, 300 - self.step as i32 * 100))?;
        } else {
            link.send_command(HostCommand::Navigation(HostNavigation::TurnChanged(TEST_ROUTE, self.turn())))?;
        }
        self.step += 1;
        self.due = Deadline::now() + Duration::from_secs(seconds);
        Ok(false)
    }
}

impl CarManager {
    pub(crate) fn drive_diagnostic_hud(&self) -> AppResult<()> {
        let mut metadata = self.metadata_state();
        let Some(hud) = &mut metadata.hud else { return Ok(()) };
        if Deadline::now() < hud.due {
            return Ok(());
        }
        // Step zero is reserved while waiting for TBT. On HTTP cancellation
        // or timeout retire the test route without ever sending a turn.
        let result = if hud.step == 0 {
            hud.end(self).map(|_| true)
        } else {
            hud.advance(self)
        };
        match result {
            Ok(false) => {}
            Ok(true) => metadata.hud = None,
            Err(error)
                if matches!(
                    error.downcast_ref::<mpsc::error::TrySendError<HostCommand>>(),
                    Some(mpsc::error::TrySendError::Full(_))
                ) =>
            {
                log::debug!("retry OpenLife HUD diagnostic on next tick: {error:#?}");
            }
            Err(error) => {
                metadata.hud = None;
                return Err(error);
            }
        }
        Ok(())
    }

    pub(super) async fn diagnostic_hud(&self, request: HudRequest) -> AppResult<serde_json::Value> {
        let mode = request.mode;
        let needs_tbt = mode != HudMode::Assistant;
        {
            let mut metadata = self.metadata_state();
            if mode == HudMode::Stop {
                if let Some(hud) = &metadata.hud {
                    hud.end(self)?;
                    metadata.hud = None;
                }
                return Ok(json!({"stopped":true}));
            }
            self.require_diagnostic_hu()?;
            if metadata.hud.is_some() {
                return Err("HUD test already running".into());
            }
            if metadata.route_active() || metadata.navigation_pending() {
                return Err("active navigation owns the HUD".into());
            }
            let guide_tx = if needs_tbt {
                self.send_command(HostCommand::Navigation(HostNavigation::RouteStarted(TEST_ROUTE)))?;
                None
            } else {
                let tx = metadata.guide_tx.as_ref().ok_or("HUD guide unavailable")?;
                // Only one HUD producer runs. Keep room for every update and
                // HIDE even when the transport stalls for the entire test.
                if tx.capacity() != tx.max_capacity() {
                    return Err("previous HUD guide still queued".into());
                }
                Some(tx.clone())
            };
            metadata.hud = Some(DiagnosticHud {
                request,
                guide_tx,
                step: 0,
                due: Deadline::now() + Duration::from_secs(5),
            });
        }
        if needs_tbt {
            timeout(Duration::from_secs(2), async {
                while !self.0.tbt_subscribed.load(Ordering::Acquire) {
                    self.require_diagnostic_hu()?;
                    sleep(POLL).await;
                }
                AppResult::Ok(())
            })
            .await
            .map_err(|error| format!("HU has not started CarLife turn-by-turn subscription: {error}"))??;
        }
        let mut metadata = self.metadata_state();
        let hud = metadata
            .hud
            .as_mut()
            .ok_or("HUD test interrupted by navigation or disconnect")?;
        hud.advance(self)?;
        Ok(json!({"mode":mode,"queued":true,"subscribed":needs_tbt.then_some(true),"peer_display_confirmed":false}))
    }
}
