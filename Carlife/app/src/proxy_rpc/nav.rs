use crate::{carlife_output::native_bridge::MAX_ARTWORK_BYTES, monitor::Monitor, proxy_rpc::metadata_mapping::MetadataAdapter};
use async_trait::async_trait;
use catplay_csm::{
    decoder::{CsmFlag, CsmPacketBox, CsmPacketId},
    files::FileTransferSetupMetaType,
    msg::*,
};
use catplay_iap2_client::{CsmClientHandleRef, CsmFileTransferEvent, CsmSession, CsmSessionResult, tokio::ClientSessionHelper};
use catplay_mfi::MfiDeficeRef;
use serde_json::json;
use std::{collections::VecDeque, time::Instant};
pub(crate) const DISPLAY_ID: u16 = 4002;
const ARTWORK_CACHE_LIMIT: usize = 5;

// Bound both arrays independently. A missing packed TLV stays null, an empty one stays [].
fn prefix(values: &[u16]) -> &[u16] {
    &values[..values.len().min(8)]
}

pub struct NavSession {
    mfi: MfiDeficeRef,
    id: IdentificationInformation,
    monitor: Monitor,
    link: crate::proxy_rpc::car_manager::CarManager,
    epoch: u64,
    subscribed: bool,
    identified: bool,
    authenticated: bool,
    next_artwork_id: Option<u8>,
    last_artwork_id: Option<u8>,
    artwork_cache: VecDeque<(u8, Vec<u8>)>,
    current_pid: Option<u64>,
}
impl NavSession {
    fn cache_artwork(&mut self, id: u8, bytes: Vec<u8>) {
        self.artwork_cache.retain(|(existing, _)| *existing != id);
        if self.artwork_cache.len() >= ARTWORK_CACHE_LIMIT {
            self.artwork_cache.pop_front();
        }
        self.artwork_cache.push_back((id, bytes));
    }
    fn take_cached_artwork(&mut self, id: u8) -> Option<Vec<u8>> {
        let pos = self.artwork_cache.iter().position(|(existing, _)| *existing == id)?;
        let (_, bytes) = self.artwork_cache.remove(pos)?;
        // Refresh recency while keeping a copy in case the phone reuses this ID.
        self.artwork_cache.push_back((id, bytes.clone()));
        Some(bytes)
    }
    fn apply_artwork(&mut self, id: u8, data: Vec<u8>) {
        self.last_artwork_id = Some(id);
        self.next_artwork_id = None;
        if data.is_empty() {
            log::info!("iPhone artwork cleared (empty transfer id={id})");
            self.link.clear_native_artwork();
        } else {
            log::info!("iPhone artwork received id={id} bytes={}", data.len());
            self.link.update_native_artwork(data);
        }
    }
    pub fn new(mfi: MfiDeficeRef, monitor: Monitor, link: crate::proxy_rpc::car_manager::CarManager, phone: u64) -> Self {
        let id = IdentificationInformation {
            name: "CatPlay P2L".into(),
            model_identifier: "Linux".into(),
            manufacturer: "lycarplay".into(),
            serial_number: "LY0123456789".into(),
            firmware_version: env!("CARGO_PKG_VERSION").into(),
            hardware_version: "linux".into(),
            messages_sent_by_accessory: IdentificationInformation::pack_ids(&[
                AuthenticationCertificate::PACKET_ID,
                AuthenticationResponse::PACKET_ID,
                StartNowPlayingUpdates::PACKET_ID,
                StopNowPlayingUpdates::PACKET_ID,
                StartRouteGuidanceUpdates::PACKET_ID,
                StopRouteGuidanceUpdates::PACKET_ID,
            ]),
            messages_received_from_device: IdentificationInformation::pack_ids(&[
                RequestAuthenticationCertificate::PACKET_ID,
                RequestAuthenticationChallengeResponse::PACKET_ID,
                AuthenticationFailed::PACKET_ID,
                AuthenticationSucceeded::PACKET_ID,
                RouteGuidanceUpdate::PACKET_ID,
                RouteGuidanceManeuverInformation::PACKET_ID,
                LaneGuidanceInformation::PACKET_ID,
                NowPlayingUpdate::PACKET_ID,
            ]),
            power_providing_capability: PowerProvidingCapability::Advanced,
            maximum_current_drawn_from_device: 0,
            supported_language: vec!["en".into()],
            current_language: "en".into(),
            wireless_car_play_transport_component: vec![WirelessCarPlayTransportComponent {
                transport_component_identifier: 2,
                transport_component_name: "Wireless".into(),
                transport_supports_iap2_connection: CsmFlag::Yes,
                transport_supports_car_play: CsmFlag::Yes,
                ..Default::default()
            }],
            route_guidance_display_component: vec![RouteGuidanceDisplayComponent {
                identifier: DISPLAY_ID,
                name: "Honda HUD".into(),
                max_current_road_name_length: Some(64),
                max_destination_name_length: Some(64),
                max_after_maneuver_road_name_length: Some(64),
                max_maneuver_description_length: Some(128),
                max_guidance_maneuver_storage_capacity: Some(8),
                max_lane_guidance_description_length: Some(64),
                max_lane_guidance_storage_capacity: Some(8),
            }],
            ..Default::default()
        };
        Self {
            mfi,
            id,
            epoch: link.open_metadata(phone),
            link,
            monitor,
            subscribed: false,
            identified: false,
            authenticated: false,
            next_artwork_id: None,
            last_artwork_id: None,
            artwork_cache: VecDeque::new(),
            current_pid: None,
        }
    }
}

impl Drop for NavSession {
    fn drop(&mut self) {
        self.link.close_metadata(self.epoch);
    }
}
#[async_trait]
impl CsmSession for NavSession {
    fn supports_file_transfer(&self) -> bool {
        self.link.native_usb()
    }
    async fn on_file_event(&mut self, id: u8, ev: CsmFileTransferEvent, _handle: CsmClientHandleRef) -> CsmSessionResult<()> {
        if !self.link.native_usb() {
            return Ok(());
        }
        let artwork_type: u16 = FileTransferSetupMetaType::NowPlayingArtworkData.into();
        match ev {
            CsmFileTransferEvent::Offer { size, file_type, .. } => {
                if file_type != artwork_type || size > MAX_ARTWORK_BYTES as u64 {
                    if Some(id) == self.next_artwork_id {
                        log::warn!("ignoring iPhone artwork offer id={id} file_type={file_type} size={size}");
                        self.next_artwork_id = None;
                    }
                }
            }
            CsmFileTransferEvent::Completed {
                data,
                size,
                file_type,
                ..
            } => {
                if file_type != artwork_type || size > MAX_ARTWORK_BYTES as u64 {
                    if Some(id) == self.next_artwork_id {
                        log::warn!("ignoring iPhone artwork transfer id={id} file_type={file_type} size={size}");
                        self.next_artwork_id = None;
                    }
                    return Ok(());
                }
                // Cache recent artwork transfers so out-of-order FileTransfer/NowPlayingUpdate
                // arrivals and reused transfer IDs still match.
                self.cache_artwork(id, data.clone());
                if Some(id) == self.next_artwork_id {
                    self.apply_artwork(id, data);
                } else {
                    log::debug!("cached out-of-order iPhone artwork id={id} bytes={}", data.len());
                }
            }
            CsmFileTransferEvent::Cancelled => {
                if Some(id) == self.next_artwork_id {
                    log::warn!("iPhone artwork transfer cancelled id={id}");
                    self.next_artwork_id = None;
                }
            }
        }
        Ok(())
    }
    async fn start(&mut self, _: CsmClientHandleRef) -> CsmSessionResult<()> {
        self.monitor
            .emit(json!({"event":"iap2_link_started","transport":"AirPlay","navigation_received":false}));
        Ok(())
    }
    async fn respond(&mut self, packet: CsmPacketBox, handle: CsmClientHandleRef) -> CsmSessionResult<()> {
        if let Some(update) = packet.cast::<RouteGuidanceUpdate>() {
            self.monitor
                .emit(json!({"event":"navigation_update","iap2_id":"0x5201","source":"phone_csm"}));
            let state = self.link.metadata_for(self.epoch);
            let now = Instant::now();
            self.link.timeline("phone->app", "iap2.route", || {
                let ids = &update.route_guidance_display_component_id;
                let list = update.route_guidance_maneuver_current_list.as_ref();
                let (filter, end, expiry) = match &state {
                    None => (Some("stale_epoch"), None, None),
                    Some(state) if !state.adapter.accepts_route(update) => (Some("display_id"), None, None),
                    Some(state) => match MetadataAdapter::end_reason(update) {
                        Some(reason) => (None, Some(reason), None),
                        None => (None, None, state.adapter.expiry_reason(now)),
                    },
                };
                json!({
                    "epoch": self.epoch, "iap2_id": "0x5201", "filter": filter, "end": end, "expiry": expiry,
                    "display_ids": prefix(ids), "display_count": ids.len(),
                    "route_state": update.route_guidance_state.map(u8::from),
                    "maneuver_state": update.maneuver_state.map(u8::from),
                    "supported": update.source_supports_route_guidance, "visible": update.route_guidance_visible_in_app,
                    "maneuvers": list.map(|v| prefix(v)), "maneuver_count": list.map(|v| v.len()),
                    "maneuver_total": update.route_guidance_maneuver_total_count,
                    "remaining_m": update.distance_remaining_to_next_maneuver,
                    "road_bytes": update.current_road_name.as_ref().map(|v| v.len()),
                })
            });
            let Some(mut state) = state else { return Ok(()) };
            let events = state.adapter.route_update(update, now).map_err(|error| {
                self.link
                    .timeline("app", "navigation.rejected", || json!({"epoch": self.epoch, "iap2_id":"0x5201"}));
                format!("map iAP2 RouteGuidanceUpdate 0x5201: {error:#?}")
            })?;
            for event in events.into_iter().flatten() {
                state.navigation(&self.link, event, "iap2.route");
            }
            if let Some(kind) = state.adapter.unmapped_maneuver() {
                self.monitor
                    .emit(json!({"event":"navigation_metadata_unmapped","apple_maneuver":kind}));
            }
        }
        if let Some(update) = packet.cast::<RouteGuidanceManeuverInformation>() {
            self.monitor
                .emit(json!({"event":"navigation_maneuver","iap2_id":"0x5202","source":"phone_csm"}));
            let state = self.link.metadata_for(self.epoch);
            let now = Instant::now();
            self.link.timeline("phone->app", "iap2.maneuver", || {
                let (filter, expiry) = match &state {
                    None => (Some("stale_epoch"), None),
                    Some(state) if !state.adapter.accepts_maneuver(update) => (Some("display_id"), None),
                    Some(state) => (None, state.adapter.expiry_reason(now)),
                };
                json!({
                    "epoch": self.epoch, "iap2_id": "0x5202", "filter": filter, "expiry": expiry,
                    "display_id": update.route_guidance_display_component_id, "index": update.index,
                    "maneuver_type": update.maneuver_type.map(u8::from),
                    "driving_side": update.driving_side.map(u8::from), "distance_m": update.distance_between_maneuver,
                    "road_bytes": update.after_maneuver_road_name.as_ref().map(|v| v.len()),
                })
            });
            let Some(mut state) = state else { return Ok(()) };
            let event = state
                .adapter
                .maneuver_update(update, now)
                .map_err(|error| {
                    self.link
                        .timeline("app", "navigation.rejected", || json!({"epoch": self.epoch, "iap2_id":"0x5202"}));
                    format!("map iAP2 RouteGuidanceManeuverInformation 0x5202: {error:#?}")
                })?;
            if let Some(event) = event {
                state.navigation(&self.link, event, "iap2.maneuver");
            }
            if let Some(kind) = state.adapter.unmapped_maneuver() {
                self.monitor
                    .emit(json!({"event":"navigation_metadata_unmapped","apple_maneuver":kind}));
            }
        }
        if packet.cast::<LaneGuidanceInformation>().is_some() {
            self.monitor
                .emit(json!({"event":"navigation_lanes","source":"phone_csm"}));
        }
        if let Some(update) = packet.cast::<NowPlayingUpdate>() {
            self.monitor
                .emit(json!({"event":"now_playing_update","iap2_id":"0x5001","source":"phone_csm"}));
            if self.link.metadata_for(self.epoch).is_none() {
                return Ok(());
            }
            if self.link.native_usb() {
                if let Some(item) = update.media_item_attributes.as_ref() {
                    let pid_changed = item
                        .media_item_persistent_identifier
                        .is_some_and(|pid| self.current_pid.is_some() && self.current_pid != Some(pid));
                    if pid_changed {
                        self.next_artwork_id = None;
                        self.last_artwork_id = None;
                    }
                    if let Some(artwork_id) = item.media_item_artwork_file_transfer_identifier {
                        if Some(artwork_id) != self.last_artwork_id {
                            if let Some(cached) = self.take_cached_artwork(artwork_id) {
                                log::info!("iPhone artwork matched cache id={artwork_id} bytes={}", cached.len());
                                self.apply_artwork(artwork_id, cached);
                            } else if Some(artwork_id) != self.next_artwork_id {
                                log::info!("iPhone artwork invalidated; waiting for transfer id={artwork_id}");
                                self.next_artwork_id = Some(artwork_id);
                            }
                        }
                    } else if pid_changed {
                        self.link.clear_native_artwork();
                    }
                    if let Some(pid) = item.media_item_persistent_identifier {
                        self.current_pid = Some(pid);
                    }
                }
                self.link.update_native_now_playing(update);
            } else if let Some(mut state) = self.link.metadata_for(self.epoch) {
                let messages = state
                    .adapter
                    .now_playing(update)
                    .map_err(|error| format!("map iAP2 NowPlayingUpdate 0x5001: {error:#?}"))?;
                for item in messages.into_iter().flatten() {
                    state.playing(&self.link, item);
                }
            }
        }
        if packet.cast::<AuthenticationSucceeded>().is_some() {
            self.authenticated = true;
        }
        let auth_handled = ClientSessionHelper::handle_auth(Some(self.mfi.clone()), &packet, handle.clone()).await?;
        let handled = if auth_handled {
            false
        } else {
            ClientSessionHelper::handle_id(&packet, handle.clone(), &mut self.identified, &self.id).await?
        };
        if self.identified && self.authenticated && !self.subscribed {
            handle.send(&StartRouteGuidanceUpdates {
                route_guidance_display_component_id: vec![DISPLAY_ID],
                source_name: CsmFlag::Yes,
                source_supports_route_guidance: CsmFlag::Yes,
                supports_exit_info: CsmFlag::Yes,
                destination_time_zone_offset_minutes: CsmFlag::Yes,
                ..Default::default()
            })?;
            self.link.timeline(
                "app->phone",
                "iap2.subscribe",
                || json!({"epoch": self.epoch, "iap2_id":"0x5200", "display_id":DISPLAY_ID}),
            );
            handle.send(&StartNowPlayingUpdates {
                media_item_attributes: Some(StartNowPlayingUpdatesMediaItemAttributes {
                    media_item_persistent_identifier: CsmFlag::Yes,
                    media_item_title: CsmFlag::Yes,
                    media_item_artist: CsmFlag::Yes,
                    media_item_album_title: CsmFlag::Yes,
                    media_item_playback_duration_in_milliseconds: CsmFlag::Yes,
                    media_item_artwork_file_transfer_identifier: if self.link.native_usb() {
                        CsmFlag::Yes
                    } else {
                        CsmFlag::No
                    },
                    ..Default::default()
                }),
                playback_attributes: Some(StartNowPlayingUpdatesPlaybackAttributes {
                    playback_status: CsmFlag::Yes,
                    playback_elapsed_time_in_milliseconds: CsmFlag::Yes,
                    playback_app_name: CsmFlag::Yes,
                    playback_speed: CsmFlag::Yes,
                    playback_app_bundle_id: CsmFlag::Yes,
                    ..Default::default()
                }),
                ..Default::default()
            })?;
            self.monitor
                .emit(json!({"event":"now_playing_subscription_sent","iap2_id":"0x5000","metadata_received":false}));
            self.subscribed = true;
            self.monitor.emit(json!({"event":"navigation_subscription_sent","iap2_id":"0x5200","display_component":DISPLAY_ID,"navigation_received":false}));
        }
        if handled {
            return Ok(());
        }
        Ok(())
    }
}

#[cfg(test)]
mod artwork_tests {
    use super::*;
    use crate::{
        audio::usb_alsa::{AlsaBackend, AlsaStream, UsbAlsaMedia},
        carlife_output::native_bridge::AppToProbe,
        config::Config,
        diagnostics::Diagnostics,
        test_support::UnusedMfi,
    };
    use catplay_iap2_client::{CsmClient, CsmRemote, CsmSessionCallbacks, tokio::AsyncClient};
    use std::sync::Arc;
    use tokio::sync::mpsc;

    struct NoopAlsa;
    impl AlsaBackend for NoopAlsa {
        fn probe_rate(&self) -> Option<u32> {
            None
        }
        fn open(&self, _requested_rate: u32) -> Result<Box<dyn AlsaStream>, String> {
            Err("unused".into())
        }
    }

    #[tokio::test]
    async fn nav_session_enables_artwork_only_in_native_usb_mode() {
        let monitor = Monitor::new(Diagnostics::new());
        let aoa_link = crate::proxy_rpc::car_manager::CarManager::new(Config::default());
        let aoa_nav = NavSession::new(Arc::new(UnusedMfi), monitor.clone(), aoa_link, 1);
        assert!(!aoa_nav.supports_file_transfer());

        let native_link = crate::proxy_rpc::car_manager::CarManager::new(Config::default());
        native_link.set_usb_alsa_media(UsbAlsaMedia::start_with_backend(Arc::new(NoopAlsa)));
        let art_path = std::env::temp_dir().join(format!("p2l-nav-art-{}.jpg", std::process::id()));
        let _actor = native_link.spawn_native_actor_at(art_path.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _guard = native_link.attach_native_bridge(tx);
        // Drain initial MediaOptions and NowPlaying snapshot.
        assert!(matches!(rx.recv().await, Some(AppToProbe::MediaOptions { .. })));
        assert!(matches!(rx.recv().await, Some(AppToProbe::NowPlaying(_))));

        let mut nav = NavSession::new(Arc::new(UnusedMfi), monitor, native_link, 2);
        assert!(nav.supports_file_transfer());
        let (client, _) = AsyncClient::new(false, CsmRemote::airplay(), Box::new(CsmSessionCallbacks::noop()));
        let handle = client.handle();

        // NowPlayingUpdate sets next artwork transfer id = 130.
        nav.respond(
            NowPlayingUpdate {
                media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                    media_item_persistent_identifier: Some(10),
                    media_item_artwork_file_transfer_identifier: Some(130),
                    ..Default::default()
                }),
                playback_attributes: None,
            }
            .into(),
            handle.clone(),
        )
        .await
        .unwrap();

        // Wrong file type is ignored.
        nav.on_file_event(
            130,
            CsmFileTransferEvent::Offer {
                size: 8,
                file_type: 0x03,
                setup_data: Vec::new(),
            },
            handle.clone(),
        )
        .await
        .unwrap();
        assert!(nav.next_artwork_id.is_none());

        // Valid artwork transfer writes atomically and emits AppToProbe::Artwork.
        let jpeg = vec![0xFFu8, 0xD8, 0xFF, 0xD9];
        nav.respond(
            NowPlayingUpdate {
                media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                    media_item_persistent_identifier: Some(10),
                    media_item_artwork_file_transfer_identifier: Some(131),
                    ..Default::default()
                }),
                playback_attributes: None,
            }
            .into(),
            handle.clone(),
        )
        .await
        .unwrap();
        nav.on_file_event(
            131,
            CsmFileTransferEvent::Completed {
                size: jpeg.len() as u64,
                data: jpeg.clone(),
                file_type: FileTransferSetupMetaType::NowPlayingArtworkData.into(),
                setup_data: Vec::new(),
            },
            handle.clone(),
        )
        .await
        .unwrap();
        let art_msg = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if let Some(AppToProbe::Artwork { seq, path }) = rx.recv().await {
                    return (seq, path);
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(art_msg.0, 1);
        assert_eq!(std::fs::read(&art_path).unwrap(), jpeg);

        // Track change without artwork id clears artwork and removes the file.
        nav.respond(
            NowPlayingUpdate {
                media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                    media_item_persistent_identifier: Some(11),
                    media_item_artwork_file_transfer_identifier: None,
                    ..Default::default()
                }),
                playback_attributes: None,
            }
            .into(),
            handle.clone(),
        )
        .await
        .unwrap();
        let clear_msg = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if let Some(AppToProbe::Artwork { seq, path }) = rx.recv().await {
                    return (seq, path);
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(clear_msg, (2, None));
        assert!(!art_path.exists());

        // Out-of-order transfer arriving before NowPlayingUpdate is cached and emitted on match.
        let cached_jpeg = vec![0xFFu8, 0xD8, 0xFF, 0xE0, 0xFF, 0xD9];
        nav.on_file_event(
            132,
            CsmFileTransferEvent::Completed {
                size: cached_jpeg.len() as u64,
                data: cached_jpeg.clone(),
                file_type: FileTransferSetupMetaType::NowPlayingArtworkData.into(),
                setup_data: Vec::new(),
            },
            handle.clone(),
        )
        .await
        .unwrap();
        nav.respond(
            NowPlayingUpdate {
                media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                    media_item_persistent_identifier: Some(12),
                    media_item_artwork_file_transfer_identifier: Some(132),
                    ..Default::default()
                }),
                playback_attributes: None,
            }
            .into(),
            handle,
        )
        .await
        .unwrap();
        let ooo_msg = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if let Some(AppToProbe::Artwork { seq, path }) = rx.recv().await {
                    return (seq, path);
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(ooo_msg.0, 3);
        assert_eq!(std::fs::read(&art_path).unwrap(), cached_jpeg);
    }
}
