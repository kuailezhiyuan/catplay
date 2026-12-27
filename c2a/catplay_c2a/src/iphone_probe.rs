use std::{
    collections::{BTreeMap, HashMap},
    time::Instant,
};

use async_trait::async_trait;
#[cfg(feature = "output-carlife")]
use catplay_carlife_app::{
    AppToProbe, MAX_ARTWORK_BYTES, NativeBridgeListener, NativeBridgeServerRx, NativeBridgeServerTx, NativeMediaKey,
    NativeNowPlaying, NativePlaybackStatus, ProbeToApp,
};
use catplay_csm::{
    decoder::{AsCsmPacket, CsmFlag, CsmPacked, CsmPacket, CsmPacketBox, CsmPacketId, CsmPacketUtil},
    files::FileTransferSetupMetaType,
    msg::*,
};
use catplay_iap2_client::{CsmClientHandleRef, CsmSession, CsmSessionError, CsmSessionResult};
use catplay_iap2_usb_host::{CarPlayPhoneGadget, CarPlayPhoneGadgetStatus};
use catplay_mfi::{MfiVersion, detect_mfi_version};
use catplay_util::{AsyncShutdown, EventReconciler, EventSleeper};
use futures::{
    future::{Either, select},
    pin_mut,
};
#[cfg(feature = "output-carlife")]
use tokio::sync::mpsc;

const CARLIFE_EA_PROTOCOL: &str = "com.baidu.CarLifeVehicleProtocol";
const MEDIA_LIBRARY_UID: &str = "1";
const MEDIA_LIBRARY_NAME: &str = "iPhone";
const DEVICE_DISPLAY_NAME: &str = "LynxAir";

fn rejected_ids(declared: &[u16], unsupported: &[u16]) -> Option<CsmPacked<u16>> {
    let ids: Vec<_> = unsupported
        .iter()
        .copied()
        .filter(|id| declared.contains(id))
        .collect();
    (!ids.is_empty()).then(|| ids.into())
}

fn fmt_hex_ids(ids: &[u16]) -> String {
    let parts: Vec<String> = ids.iter().map(|id| format!("0x{id:04X}")).collect();
    parts.join(", ")
}

fn fmt_hex_bytes(bytes: &[u8]) -> String {
    let parts: Vec<String> = bytes.iter().map(|b| format!("{b:02X}")).collect();
    parts.join(" ")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

fn summarize_csm(packet: &dyn CsmPacket) -> String {
    if let Some(cert) = packet.cast::<AuthenticationCertificate>() {
        format!("AuthenticationCertificate(len={})", cert.authentication_certificate.data.len())
    } else if let Some(challenge) = packet.cast::<RequestAuthenticationChallengeResponse>() {
        format!(
            "RequestAuthenticationChallengeResponse(len={})",
            challenge.authentication_challenge.data.len()
        )
    } else if let Some(resp) = packet.cast::<AuthenticationResponse>() {
        format!("AuthenticationResponse(len={})", resp.authentication_response.data.len())
    } else if let Some(hid) = packet.cast::<StartHID>() {
        format!(
            "StartHID {{ id: {}, vid: 0x{:04X}, pid: 0x{:04X}, country: {:?}, desc_len: {}, desc: [{}] }}",
            hid.hid_component_identifier,
            hid.vendor_identifier,
            hid.product_identifier,
            hid.localized_keyboard_country_code,
            hid.hid_report_descriptor.data.len(),
            fmt_hex_bytes(&hid.hid_report_descriptor.data),
        )
    } else if packet.cast::<StartNowPlayingUpdates>().is_some() {
        format!("{packet:?}")
    } else {
        truncate_chars(&format!("{packet:?}"), 240)
    }
}

fn log_tx(start: Instant, packet: &dyn AsCsmPacket) {
    let elapsed = start.elapsed();
    let summary = summarize_csm(packet.as_csm());
    println!("[iphone-probe] <- TX @ {elapsed:?}: {summary}");
}

fn send_logged(start: Instant, packet: &dyn AsCsmPacket, handle: &CsmClientHandleRef) -> CsmSessionResult<()> {
    log_tx(start, packet);
    handle.send(packet)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ConsumerBit {
    report_id: Option<u8>,
    bit_offset: usize,
    usage: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ConsumerHidMap {
    has_report_ids: bool,
    bits: Vec<ConsumerBit>,
}

#[derive(Clone, Copy, Debug, Default)]
struct HidGlobalState {
    usage_page: u32,
    report_size: usize,
    report_count: usize,
    report_id: Option<u8>,
}

fn parse_hid_uint_le(data: &[u8]) -> u32 {
    let mut value = 0u32;
    for (i, &b) in data.iter().enumerate().take(4) {
        value |= u32::from(b) << (i * 8);
    }
    value
}

fn parse_consumer_hid_descriptor(desc: &[u8]) -> ConsumerHidMap {
    let mut map = ConsumerHidMap::default();
    let mut global = HidGlobalState::default();
    let mut stack: Vec<HidGlobalState> = Vec::new();
    let mut usages: Vec<u32> = Vec::new();
    let mut usage_min: Option<u32> = None;
    let mut usage_max: Option<u32> = None;
    let mut bit_offsets: BTreeMap<Option<u8>, usize> = BTreeMap::new();

    let mut pos = 0;
    while pos < desc.len() {
        let prefix = desc[pos];
        if prefix == 0xFE {
            if pos + 2 >= desc.len() {
                break;
            }
            let data_len = usize::from(desc[pos + 1]);
            pos = pos.saturating_add(3 + data_len);
            continue;
        }
        let size = match prefix & 0x03 {
            3 => 4,
            n => usize::from(n),
        };
        let kind = (prefix >> 2) & 0x03;
        let tag = (prefix >> 4) & 0x0F;
        if pos + 1 + size > desc.len() {
            break;
        }
        let data = &desc[pos + 1..pos + 1 + size];
        let val = parse_hid_uint_le(data);
        pos += 1 + size;

        match kind {
            // Main items.
            0 => {
                if tag == 0x8 {
                    // Input item.
                    let is_constant = (val & 0x01) != 0;
                    let is_variable = (val & 0x02) != 0;
                    let offset = bit_offsets.entry(global.report_id).or_insert(0);
                    if !is_constant && is_variable && global.report_size == 1 && global.usage_page == 0x0C {
                        for i in 0..global.report_count {
                            let usage = if let (Some(min), Some(max)) = (usage_min, usage_max) {
                                let candidate = min.saturating_add(i as u32);
                                (candidate <= max).then_some(candidate)
                            } else if !usages.is_empty() {
                                Some(usages[i.min(usages.len() - 1)])
                            } else {
                                None
                            };
                            if let Some(usage) = usage {
                                map.bits.push(ConsumerBit {
                                    report_id: global.report_id,
                                    bit_offset: *offset + i,
                                    usage: (usage & 0xFFFF) as u16,
                                });
                            }
                        }
                    }
                    *offset = offset.saturating_add(global.report_size.saturating_mul(global.report_count));
                }
                usages.clear();
                usage_min = None;
                usage_max = None;
            }
            // Global items.
            1 => match tag {
                0x0 => global.usage_page = val,
                0x7 => global.report_size = val as usize,
                0x8 => {
                    global.report_id = Some(val as u8);
                    map.has_report_ids = true;
                }
                0x9 => global.report_count = val as usize,
                0xA => stack.push(global),
                0xB => {
                    if let Some(saved) = stack.pop() {
                        global = saved;
                    }
                }
                _ => {}
            },
            // Local items.
            2 => match tag {
                0x0 => usages.push(val),
                0x1 => usage_min = Some(val),
                0x2 => usage_max = Some(val),
                _ => {}
            },
            _ => {}
        }
    }
    map
}

fn hid_bit_is_set(payload: &[u8], bit_offset: usize) -> bool {
    let byte_idx = bit_offset / 8;
    let bit_idx = bit_offset % 8;
    payload
        .get(byte_idx)
        .is_some_and(|b| (b & (1u8 << bit_idx)) != 0)
}

impl ConsumerHidMap {
    fn pressed_usages(&self, report: &[u8], prev_reports: &mut HashMap<Option<u8>, Vec<u8>>) -> Vec<u16> {
        let (report_id, payload) = if self.has_report_ids {
            let Some(&id) = report.first() else {
                return Vec::new();
            };
            (Some(id), &report[1..])
        } else {
            (None, report)
        };
        let prev = prev_reports.get(&report_id);
        let mut pressed = Vec::new();
        for bit in &self.bits {
            if bit.report_id != report_id {
                continue;
            }
            let cur_set = hid_bit_is_set(payload, bit.bit_offset);
            let prev_set = prev.is_some_and(|p| hid_bit_is_set(p, bit.bit_offset));
            if cur_set && !prev_set {
                pressed.push(bit.usage);
            }
        }
        prev_reports.insert(report_id, payload.to_vec());
        pressed
    }
}

struct HidComponentState {
    map: ConsumerHidMap,
    prev_reports: HashMap<Option<u8>, Vec<u8>>,
}

fn minimal_now_playing() -> NowPlayingUpdate {
    NowPlayingUpdate {
        media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
            media_item_persistent_identifier: Some(0),
            media_item_title: Some(String::new()),
            media_item_playback_duration_in_milliseconds: Some(0),
            media_item_album_title: Some(String::new()),
            media_item_artist: Some(String::new()),
            ..NowPlayingUpdateMediaItemAttributes::default()
        }),
        playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
            playback_status: Some(PlaybackStatus::Stopped),
            playback_elapsed_time_in_milliseconds: Some(0),
            playback_speed: Some(0),
            playback_app_name: Some(String::new()),
            playback_app_bundle_id: Some(String::new()),
            ..NowPlayingUpdatePlaybackAttributes::default()
        }),
    }
}

#[cfg(feature = "output-carlife")]
fn hu_requests_artwork(mask: Option<&StartNowPlayingUpdates>) -> bool {
    mask.and_then(|req| req.media_item_attributes.as_ref())
        .is_some_and(|m| matches!(m.media_item_artwork_file_transfer_identifier, CsmFlag::Yes))
}

#[cfg(feature = "output-carlife")]
fn build_now_playing_update(
    np: &NativeNowPlaying,
    mask: Option<&StartNowPlayingUpdates>,
    artwork_tx_id: Option<u8>,
) -> NowPlayingUpdate {
    let status = match np.playback_status {
        NativePlaybackStatus::Stopped => PlaybackStatus::Stopped,
        NativePlaybackStatus::Playing => PlaybackStatus::Playing,
        NativePlaybackStatus::Paused => PlaybackStatus::Paused,
    };
    let include_all = mask.is_none_or(|req| {
        req.media_item_attributes.is_none() && req.playback_attributes.is_none()
    });
    if include_all {
        return NowPlayingUpdate {
            media_item_attributes: Some(NowPlayingUpdateMediaItemAttributes {
                media_item_persistent_identifier: Some(np.pid.unwrap_or(0)),
                media_item_title: Some(np.title.clone().unwrap_or_default()),
                media_item_playback_duration_in_milliseconds: Some(np.duration_ms.unwrap_or(0)),
                media_item_album_title: Some(np.album.clone().unwrap_or_default()),
                media_item_artist: Some(np.artist.clone().unwrap_or_default()),
                media_item_artwork_file_transfer_identifier: artwork_tx_id,
                ..NowPlayingUpdateMediaItemAttributes::default()
            }),
            playback_attributes: Some(NowPlayingUpdatePlaybackAttributes {
                playback_status: Some(status),
                playback_elapsed_time_in_milliseconds: Some(np.elapsed_ms.unwrap_or(0)),
                playback_speed: Some(np.playback_speed),
                playback_app_name: Some(np.app_name.clone().unwrap_or_default()),
                playback_app_bundle_id: Some(np.app_bundle_id.clone().unwrap_or_default()),
                playback_shuffle_mode: Some(PlaybackShuffle::Off),
                playback_repeat_mode: Some(PlaybackRepeat::Off),
                ..NowPlayingUpdatePlaybackAttributes::default()
            }),
        };
    }

    let req = mask.expect("include_all is false");
    let media_item_attributes = req
        .media_item_attributes
        .as_ref()
        .map(|m| NowPlayingUpdateMediaItemAttributes {
            media_item_persistent_identifier: matches!(m.media_item_persistent_identifier, CsmFlag::Yes)
                .then_some(np.pid.unwrap_or(0)),
            media_item_title: matches!(m.media_item_title, CsmFlag::Yes)
                .then(|| np.title.clone().unwrap_or_default()),
            media_item_playback_duration_in_milliseconds: matches!(
                m.media_item_playback_duration_in_milliseconds,
                CsmFlag::Yes
            )
            .then_some(np.duration_ms.unwrap_or(0)),
            media_item_album_title: matches!(m.media_item_album_title, CsmFlag::Yes)
                .then(|| np.album.clone().unwrap_or_default()),
            media_item_artist: matches!(m.media_item_artist, CsmFlag::Yes)
                .then(|| np.artist.clone().unwrap_or_default()),
            media_item_artwork_file_transfer_identifier: matches!(
                m.media_item_artwork_file_transfer_identifier,
                CsmFlag::Yes
            )
            .then_some(artwork_tx_id)
            .flatten(),
            ..NowPlayingUpdateMediaItemAttributes::default()
        });

    let playback_attributes = req
        .playback_attributes
        .as_ref()
        .map(|p| NowPlayingUpdatePlaybackAttributes {
            playback_status: matches!(p.playback_status, CsmFlag::Yes).then_some(status),
            playback_elapsed_time_in_milliseconds: matches!(
                p.playback_elapsed_time_in_milliseconds,
                CsmFlag::Yes
            )
            .then_some(np.elapsed_ms.unwrap_or(0)),
            playback_speed: matches!(p.playback_speed, CsmFlag::Yes).then_some(np.playback_speed),
            playback_app_name: matches!(p.playback_app_name, CsmFlag::Yes)
                .then(|| np.app_name.clone().unwrap_or_default()),
            playback_app_bundle_id: matches!(p.playback_app_bundle_id, CsmFlag::Yes)
                .then(|| np.app_bundle_id.clone().unwrap_or_default()),
            playback_media_library_unique_identifier: matches!(
                p.playback_media_library_unique_identifier,
                CsmFlag::Yes
            )
            .then(|| MEDIA_LIBRARY_UID.into()),
            playback_shuffle_mode: matches!(p.playback_shuffle_mode, CsmFlag::Yes).then_some(PlaybackShuffle::Off),
            playback_repeat_mode: matches!(p.playback_repeat_mode, CsmFlag::Yes).then_some(PlaybackRepeat::Off),
            ..NowPlayingUpdatePlaybackAttributes::default()
        });

    NowPlayingUpdate {
        media_item_attributes,
        playback_attributes,
    }
}

#[cfg(feature = "output-carlife")]
enum BridgeEvent {
    StartNowPlaying(StartNowPlayingUpdates),
    StopNowPlaying,
    HidMediaKey(NativeMediaKey),
}

#[cfg(feature = "output-carlife")]
async fn recv_app(rx: &mut Option<NativeBridgeServerRx>) -> std::io::Result<Option<AppToProbe>> {
    match rx.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(feature = "output-carlife")]
type NowPlayingLogKey = (Option<u64>, Option<String>, NativePlaybackStatus, u16);

#[cfg(feature = "output-carlife")]
fn read_bounded_artwork(path: &str) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    if len > MAX_ARTWORK_BYTES as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("artwork file exceeds {MAX_ARTWORK_BYTES} bytes ({len})"),
        ));
    }
    let mut buf = Vec::with_capacity((len as usize).min(64 * 1024));
    file.take(MAX_ARTWORK_BYTES as u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > MAX_ARTWORK_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("artwork file exceeds {MAX_ARTWORK_BYTES} bytes"),
        ));
    }
    Ok(buf)
}

#[cfg(feature = "output-carlife")]
const MARQUEE_TICK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(600);
#[cfg(feature = "output-carlife")]
const MARQUEE_PAUSE_TICKS: usize = 3;

#[cfg(feature = "output-carlife")]
struct LyricMarquee {
    enabled: bool,
    width: usize,
    chars: Vec<char>,
    offset: usize,
    pause_ticks: usize,
    last_window: Option<String>,
}

#[cfg(feature = "output-carlife")]
impl Default for LyricMarquee {
    fn default() -> Self {
        Self {
            enabled: true,
            width: 16,
            chars: Vec::new(),
            offset: 0,
            pause_ticks: 0,
            last_window: None,
        }
    }
}

#[cfg(feature = "output-carlife")]
impl LyricMarquee {
    fn set_options(&mut self, enabled: bool, width: u16) -> bool {
        let width = (width.clamp(8, 32)) as usize;
        if self.enabled == enabled && self.width == width {
            return false;
        }
        self.enabled = enabled;
        self.width = width;
        self.offset = 0;
        self.pause_ticks = if self.needs_scroll() { MARQUEE_PAUSE_TICKS } else { 0 };
        self.last_window = self.compute_window();
        true
    }

    fn set_title(&mut self, title: Option<&str>) {
        let next: Vec<char> = title.map(|s| s.chars().collect()).unwrap_or_default();
        if self.chars == next {
            return;
        }
        self.chars = next;
        self.offset = 0;
        self.pause_ticks = if self.needs_scroll() { MARQUEE_PAUSE_TICKS } else { 0 };
        self.last_window = self.compute_window();
    }

    fn needs_scroll(&self) -> bool {
        self.enabled && self.width > 0 && self.chars.len() > self.width
    }

    fn compute_window(&self) -> Option<String> {
        if self.chars.is_empty() {
            return None;
        }
        if !self.needs_scroll() {
            return Some(self.chars.iter().collect());
        }
        let end = self.offset.saturating_add(self.width).min(self.chars.len());
        Some(self.chars[self.offset..end].iter().collect())
    }

    fn current_title(&self) -> Option<String> {
        self.compute_window()
    }

    fn advance(&mut self) -> Option<String> {
        if !self.needs_scroll() {
            return None;
        }
        if self.pause_ticks > 0 {
            self.pause_ticks -= 1;
            return None;
        }
        let max_offset = self.chars.len().saturating_sub(self.width);
        if self.offset < max_offset {
            self.offset += 1;
            if self.offset == max_offset {
                self.pause_ticks = MARQUEE_PAUSE_TICKS;
            }
        } else {
            self.offset = 0;
            self.pause_ticks = MARQUEE_PAUSE_TICKS;
        }
        let window = self.compute_window()?;
        if self.last_window.as_deref() == Some(window.as_str()) {
            return None;
        }
        self.last_window = Some(window.clone());
        Some(window)
    }
}

#[cfg(feature = "output-carlife")]
fn np_with_title(np: &NativeNowPlaying, title: Option<String>) -> NativeNowPlaying {
    let mut copy = np.clone();
    copy.title = title;
    copy
}

#[cfg(feature = "output-carlife")]
fn send_artwork_update(
    handle: &CsmClientHandleRef,
    mask: Option<&StartNowPlayingUpdates>,
    np: &NativeNowPlaying,
    bytes: Vec<u8>,
    log_label: &str,
) -> Option<u8> {
    if !hu_requests_artwork(mask) {
        return None;
    }
    let Some(tx_id) = handle.send_file_reserve() else {
        eprintln!("[iphone-probe] failed reserving file transfer ID for {log_label}");
        return None;
    };
    let len = bytes.len();
    let update = build_now_playing_update(np, mask, Some(tx_id));
    if let Err(error) = handle.send(&update) {
        handle.send_file_cancel_reserved(tx_id);
        eprintln!("[iphone-probe] failed sending NowPlayingUpdate with artwork id={tx_id}: {error}");
        return None;
    }
    println!("[iphone-probe] <- TX artwork ({log_label}) id={tx_id} bytes={len}");
    handle.send_file(tx_id, FileTransferSetupMetaType::NowPlayingArtworkData.into(), &[], bytes);
    Some(tx_id)
}

#[cfg(feature = "output-carlife")]
#[derive(Default)]
struct StartupPlay {
    ready: bool,
    requested: Option<Instant>,
}

#[cfg(feature = "output-carlife")]
impl StartupPlay {
    // A Civic sends Play a few seconds after USB identification, often before wireless RECORD.
    fn key(&mut self, key: NativeMediaKey, now: Instant) -> Option<NativeMediaKey> {
        if key == NativeMediaKey::Play && !self.ready {
            self.requested = Some(now);
            println!("[iphone-probe] holding Play until CarPlay RECORD");
            return None;
        }
        if matches!(key, NativeMediaKey::Pause | NativeMediaKey::PlayPause) {
            self.requested = None;
        }
        Some(key)
    }

    fn session(&mut self, ready: bool, playing: bool, now: Instant) -> Option<NativeMediaKey> {
        self.ready = ready;
        let age = now.duration_since(self.requested.take()?);
        let replay = ready && !playing && age < std::time::Duration::from_secs(30);
        println!("[iphone-probe] pending Play age={age:?} ready={ready} playing={playing} replay={replay}");
        replay.then_some(NativeMediaKey::Play)
    }
}

#[cfg(feature = "output-carlife")]
async fn run_bridge_actor(
    listener: NativeBridgeListener,
    handle: CsmClientHandleRef,
    mut session_rx: mpsc::UnboundedReceiver<BridgeEvent>,
    start: Instant,
) {
    let mut startup = StartupPlay::default();
    let mut app_rx: Option<NativeBridgeServerRx> = None;
    let mut app_tx: Option<NativeBridgeServerTx> = None;
    let mut subscribed = false;
    let mut mask: Option<StartNowPlayingUpdates> = None;
    let mut latest_np = NativeNowPlaying::default();
    let mut last_logged_np: Option<NowPlayingLogKey> = None;
    let mut latest_artwork: Option<(u64, Vec<u8>)> = None;
    let mut sent_artwork_seq: Option<u64> = None;
    let mut sent_artwork_tx_id: Option<u8> = None;
    let mut artwork_enabled = true;
    let mut marquee = LyricMarquee::default();
    let mut marquee_tick = tokio::time::interval(MARQUEE_TICK_INTERVAL);
    marquee_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let mut forward = None;
        let mut disconnected = false;
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((rx, tx)) => {
                        if app_tx.is_some() {
                            startup = StartupPlay::default();
                        }
                        app_rx = Some(rx);
                        app_tx = Some(tx);
                        latest_np = NativeNowPlaying::default();
                        last_logged_np = None;
                        latest_artwork = None;
                        sent_artwork_seq = None;
                        sent_artwork_tx_id = None;
                        marquee.set_title(None);
                    }
                    Err(error) => {
                        eprintln!("[iphone-probe] accept CarLife app: {error}");
                        return;
                    }
                }
            }
            _ = marquee_tick.tick(), if subscribed && marquee.needs_scroll() && latest_np.playback_status == NativePlaybackStatus::Playing => {
                if let Some(window) = marquee.advance() {
                    let view = np_with_title(&latest_np, Some(window));
                    let update = build_now_playing_update(&view, mask.as_ref(), sent_artwork_tx_id);
                    if let Err(error) = handle.send(&update) {
                        eprintln!("[iphone-probe] failed sending marquee NowPlayingUpdate: {error}");
                    }
                }
            }
            incoming = recv_app(&mut app_rx), if app_rx.is_some() => {
                match incoming {
                    Ok(Some(AppToProbe::MediaKeysPassthrough)) => {
                        startup = StartupPlay { ready: true, requested: None };
                    }
                    Ok(Some(AppToProbe::PhoneSession { ready, playing })) => {
                        forward = startup.session(ready, playing, Instant::now());
                    }
                    Ok(Some(AppToProbe::MediaOptions {
                        artwork_enabled: next_artwork,
                        lyric_marquee,
                        lyric_marquee_width,
                    })) => {
                        let prev_artwork = artwork_enabled;
                        artwork_enabled = next_artwork;
                        if prev_artwork && !artwork_enabled {
                            sent_artwork_tx_id = None;
                            if sent_artwork_seq.take().is_some() && subscribed {
                                let view = np_with_title(&latest_np, marquee.current_title());
                                send_artwork_update(&handle, mask.as_ref(), &view, Vec::new(), "disabled");
                            }
                        } else if !prev_artwork
                            && artwork_enabled
                            && subscribed
                            && let Some((seq, bytes)) = latest_artwork.as_ref()
                        {
                            let view = np_with_title(&latest_np, marquee.current_title());
                            if let Some(tx_id) = send_artwork_update(&handle, mask.as_ref(), &view, bytes.clone(), "enabled") {
                                sent_artwork_seq = Some(*seq);
                                sent_artwork_tx_id = Some(tx_id);
                            }
                        }
                        if marquee.set_options(lyric_marquee, lyric_marquee_width) && subscribed {
                            let view = np_with_title(&latest_np, marquee.current_title());
                            let update = build_now_playing_update(&view, mask.as_ref(), sent_artwork_tx_id);
                            if let Err(error) = handle.send(&update) {
                                eprintln!("[iphone-probe] failed sending updated marquee NowPlayingUpdate: {error}");
                            }
                        }
                    }
                    Ok(Some(AppToProbe::NowPlaying(np))) => {
                        let key = (np.pid, np.title.clone(), np.playback_status, np.playback_speed);
                        let changed = last_logged_np.as_ref() != Some(&key);
                        if changed {
                            last_logged_np = Some(key);
                        }
                        marquee.set_title(np.title.as_deref());
                        if np.alsa_active || np.playback_status == NativePlaybackStatus::Playing {
                            startup.requested = None;
                        }
                        latest_np = np;
                        if subscribed {
                            let view = np_with_title(&latest_np, marquee.current_title());
                            let update = build_now_playing_update(&view, mask.as_ref(), sent_artwork_tx_id);
                            if changed {
                                println!(
                                    "[iphone-probe] <- TX NowPlayingUpdate status={:?} speed={} alsa={} title={:?}",
                                    latest_np.playback_status, latest_np.playback_speed, latest_np.alsa_active, latest_np.title
                                );
                            }
                            if let Err(error) = handle.send(&update) {
                                eprintln!("[iphone-probe] failed sending NowPlayingUpdate: {error}");
                            }
                        } else if changed {
                            println!(
                                "[iphone-probe] (unsubscribed) NowPlaying status={:?} speed={} alsa={} title={:?}",
                                latest_np.playback_status, latest_np.playback_speed, latest_np.alsa_active, latest_np.title
                            );
                        }
                    }
                    Ok(Some(AppToProbe::Artwork { seq, path })) => {
                        match path {
                            Some(path) => match read_bounded_artwork(&path) {
                                Ok(bytes) => {
                                    latest_artwork = Some((seq, bytes.clone()));
                                    if artwork_enabled
                                        && subscribed
                                        && sent_artwork_seq != Some(seq)
                                    {
                                        let view = np_with_title(&latest_np, marquee.current_title());
                                        if let Some(tx_id) = send_artwork_update(&handle, mask.as_ref(), &view, bytes, "update") {
                                            sent_artwork_seq = Some(seq);
                                            sent_artwork_tx_id = Some(tx_id);
                                        }
                                    }
                                }
                                Err(error) => {
                                    eprintln!("[iphone-probe] failed reading artwork {path}: {error}");
                                }
                            },
                            None => {
                                latest_artwork = None;
                                sent_artwork_tx_id = None;
                                if sent_artwork_seq.take().is_some() && subscribed {
                                    let view = np_with_title(&latest_np, marquee.current_title());
                                    send_artwork_update(&handle, mask.as_ref(), &view, Vec::new(), "clear");
                                }
                            }
                        }
                    }
                    Ok(None) => {
                        disconnected = true;
                    }
                    Err(error) => {
                        eprintln!("[iphone-probe] wait for CarLife app disconnect: {error}");
                        disconnected = true;
                    }
                }
            }
            event = session_rx.recv() => {
                let Some(event) = event else { break };
                match event {
                    BridgeEvent::StartNowPlaying(req) => {
                        mask = Some(req);
                        subscribed = true;
                        sent_artwork_seq = None;
                        sent_artwork_tx_id = None;
                        let view = np_with_title(&latest_np, marquee.current_title());
                        if artwork_enabled
                            && let Some((seq, bytes)) = latest_artwork.as_ref()
                            && let Some(tx_id) = send_artwork_update(&handle, mask.as_ref(), &view, bytes.clone(), "initial")
                        {
                            sent_artwork_seq = Some(*seq);
                            sent_artwork_tx_id = Some(tx_id);
                        } else {
                            let update = build_now_playing_update(&view, mask.as_ref(), None);
                            if let Err(error) = send_logged(start, &update, &handle) {
                                eprintln!("[iphone-probe] failed sending initial NowPlayingUpdate: {error}");
                            }
                        }
                    }
                    BridgeEvent::StopNowPlaying => {
                        startup.requested = None;
                        subscribed = false;
                        sent_artwork_seq = None;
                        sent_artwork_tx_id = None;
                    }
                    BridgeEvent::HidMediaKey(key) => {
                        if key == NativeMediaKey::Play && subscribed {
                            let view = np_with_title(&latest_np, marquee.current_title());
                            let update = build_now_playing_update(&view, mask.as_ref(), sent_artwork_tx_id);
                            if let Err(error) = send_logged(start, &update, &handle) {
                                eprintln!("[iphone-probe] failed refreshing NowPlayingUpdate: {error}");
                            }
                        }
                        forward = startup.key(key, Instant::now());
                    }
                }
            }
        }
        if let (Some(key), Some(tx)) = (forward, app_tx.as_mut())
            && let Err(error) = tx.send(&ProbeToApp::MediaKey { key }).await
        {
            eprintln!("[iphone-probe] write CarLife bridge message: {error}");
            disconnected = true;
        }
        if disconnected {
            startup = StartupPlay::default();
            app_rx = None;
            app_tx = None;
            latest_np = NativeNowPlaying::default();
            last_logged_np = None;
            latest_artwork = None;
            marquee.set_title(None);
            let had_sent = sent_artwork_seq.take().is_some();
            sent_artwork_tx_id = None;
            if subscribed {
                if had_sent && send_artwork_update(&handle, mask.as_ref(), &latest_np, Vec::new(), "clear-on-disconnect").is_some() {
                    continue;
                }
                let update = build_now_playing_update(&latest_np, mask.as_ref(), None);
                if let Err(error) = send_logged(start, &update, &handle) {
                    eprintln!("[iphone-probe] failed sending stopped NowPlayingUpdate: {error}");
                }
            }
        }
    }
}

struct ProbeIap2Session {
    open_ea: bool,
    rejected_start_session: bool,
    ea_started: bool,
    start: Instant,
    hid_components: HashMap<u16, HidComponentState>,
    #[cfg(feature = "output-carlife")]
    bridge_tx: Option<mpsc::UnboundedSender<BridgeEvent>>,
    #[cfg(feature = "output-carlife")]
    _bridge_task: Option<catplay_util::AbortOnDropHandle<()>>,
    #[cfg(all(test, feature = "output-carlife"))]
    bridge_addr: Option<String>,
}

impl ProbeIap2Session {
    fn new(open_ea: bool) -> Self {
        Self {
            open_ea,
            rejected_start_session: false,
            ea_started: false,
            start: Instant::now(),
            hid_components: HashMap::new(),
            #[cfg(feature = "output-carlife")]
            bridge_tx: None,
            #[cfg(feature = "output-carlife")]
            _bridge_task: None,
            #[cfg(all(test, feature = "output-carlife"))]
            bridge_addr: None,
        }
    }

    #[cfg(all(test, feature = "output-carlife"))]
    fn new_with_bridge_addr(open_ea: bool, addr: String) -> Self {
        let mut session = Self::new(open_ea);
        session.bridge_addr = Some(addr);
        session
    }

    fn send(&self, packet: &dyn AsCsmPacket, handle: &CsmClientHandleRef) -> CsmSessionResult<()> {
        send_logged(self.start, packet, handle)
    }

    fn print_identification(&self, id: &IdentificationInformation) {
        println!("[iphone-probe] === iAP2 IdentificationInformation ===");
        println!("  name: {}", id.name);
        println!("  manufacturer: {}", id.manufacturer);
        println!("  model_identifier: {}", id.model_identifier);
        println!("  serial_number: {}", id.serial_number);
        println!("  firmware_version: {}", id.firmware_version);
        println!("  hardware_version: {}", id.hardware_version);
        println!("  product_plan_uid: {}", id.product_plan_uid);
        println!("  power_providing_capability: {:?}", id.power_providing_capability);
        println!("  maximum_current_drawn_from_device: {} mA", id.maximum_current_drawn_from_device);
        println!("  usb_device_transport_component: {:?}", id.usb_device_transport_component);
        println!("  usb_host_transport_component: {:?}", id.usb_host_transport_component);
        println!("  messages_sent_by_accessory: [{}]", fmt_hex_ids(&id.messages_sent_by_accessory));
        println!(
            "  messages_received_from_device: [{}]",
            fmt_hex_ids(&id.messages_received_from_device)
        );

        let mut found_carlife = false;
        if id.supported_external_accessory_protocol.is_empty() {
            println!("  supported_external_accessory_protocol: (none)");
        } else {
            println!(
                "  supported_external_accessory_protocol ({}):",
                id.supported_external_accessory_protocol.len()
            );
            for proto in &id.supported_external_accessory_protocol {
                let is_carlife = proto.external_accessory_protocol_name == CARLIFE_EA_PROTOCOL;
                if is_carlife {
                    found_carlife = true;
                }
                let marker = if is_carlife { "  <-- CARLIFE EA MATCH" } else { "" };
                println!(
                    "    id={} name=\"{}\" match_action={:?} car_play={:?} native_transport={:?}{marker}",
                    proto.external_accessory_protocol_identifier,
                    proto.external_accessory_protocol_name,
                    proto.external_accessory_protocol_match_action,
                    proto.external_accessory_protocol_car_play,
                    proto.native_transport_component_identifier,
                );
            }
        }
        println!(
            "  carlife_ea_advertised={found_carlife} usb_audio_0xDA00={} usb_audio_0xDA01={} ea_start_0xEA00={} ea_status_0xEA03={}",
            id.wants_rx(StartUSBDeviceModeAudio::PACKET_ID) || id.wants_tx(StartUSBDeviceModeAudio::PACKET_ID),
            id.wants_rx(USBDeviceModeAudioInformation::PACKET_ID) || id.wants_tx(USBDeviceModeAudioInformation::PACKET_ID),
            id.wants_rx(StartExternalAccessoryProtocolSession::PACKET_ID) || id.wants_tx(StartExternalAccessoryProtocolSession::PACKET_ID),
            id.wants_rx(StatusExternalAccessoryProtocolSession::PACKET_ID)
                || id.wants_tx(StatusExternalAccessoryProtocolSession::PACKET_ID),
        );
    }

    fn handle_hid_report(&mut self, report: &AccessoryHIDReport) {
        let Some(component) = self.hid_components.get_mut(&report.hid_component_identifier) else {
            return;
        };
        let pressed = component
            .map
            .pressed_usages(&report.hid_report.data, &mut component.prev_reports);
        for usage in pressed {
            #[cfg(feature = "output-carlife")]
            let key = match usage {
                0x00B0 => {
                    println!("[iphone-probe] HID usage 0xB0 (Play) pressed");
                    Some(NativeMediaKey::Play)
                }
                0x00B5 => {
                    println!("[iphone-probe] HID usage 0xB5 (Next) pressed");
                    Some(NativeMediaKey::Next)
                }
                0x00B6 => {
                    println!("[iphone-probe] HID usage 0xB6 (Prev) pressed");
                    Some(NativeMediaKey::Prev)
                }
                0x00B1 | 0x00B7 => {
                    println!("[iphone-probe] HID usage 0x{usage:02X} (Pause/Stop) pressed");
                    Some(NativeMediaKey::Pause)
                }
                0x00CD => {
                    println!("[iphone-probe] HID usage 0xCD (Play/Pause) pressed");
                    Some(NativeMediaKey::PlayPause)
                }
                other => {
                    println!("[iphone-probe] HID usage 0x{other:04X} pressed (unmapped)");
                    None
                }
            };
            #[cfg(feature = "output-carlife")]
            if let Some(key) = key
                && let Some(tx) = self.bridge_tx.as_ref()
            {
                if let Err(error) = tx.send(BridgeEvent::HidMediaKey(key)) {
                    eprintln!("[iphone-probe] queue HID {key:?}: {error}");
                }
            }
            #[cfg(not(feature = "output-carlife"))]
            println!("[iphone-probe] HID usage 0x{usage:04X} pressed");
        }
    }
}

#[async_trait]
impl CsmSession for ProbeIap2Session {
    fn supports_file_transfer(&self) -> bool {
        cfg!(feature = "output-carlife") && self.open_ea
    }

    async fn start(&mut self, handle: CsmClientHandleRef) -> CsmSessionResult<()> {
        self.start = Instant::now();
        println!("[iphone-probe] iAP2 session started (downgrade={})", handle.is_downgrade());
        if !handle.is_downgrade() {
            // Probe the accessory response before requesting identification.
            self.send(&RequestAuthenticationCertificate::default(), &handle)?;
        }
        Ok(())
    }

    async fn respond(&mut self, packet: CsmPacketBox, handle: CsmClientHandleRef) -> CsmSessionResult<()> {
        let elapsed = self.start.elapsed();
        let summary = summarize_csm(packet.as_ref());
        println!("[iphone-probe] -> RX @ {elapsed:?}: {summary}");

        if let Some(cert) = packet.cast::<AuthenticationCertificate>() {
            let cert_len = cert.authentication_certificate.data.len();
            let mfi_version = detect_mfi_version(&cert.authentication_certificate.data);
            let challenge_len = match mfi_version {
                MfiVersion::V2 => 20,
                MfiVersion::V3 => 32,
            };
            println!("[iphone-probe] MFi cert ({mfi_version:?}, {cert_len} bytes); sending {challenge_len}-byte challenge");
            self.send(
                &RequestAuthenticationChallengeResponse {
                    authentication_challenge: vec![0x42u8; challenge_len].into(),
                },
                &handle,
            )?;
        }

        if let Some(resp) = packet.cast::<AuthenticationResponse>() {
            let resp_len = resp.authentication_response.data.len();
            println!(
                "[iphone-probe] MFi AuthenticationResponse ({resp_len} bytes); simulating AuthenticationSucceeded (certificate and signature NOT verified)"
            );
            self.send(&AuthenticationSucceeded::default(), &handle)?;
            self.send(&StartIdentification::default(), &handle)?;
        }

        if let Some(id) = IdentificationInformation::cast(&packet) {
            self.print_identification(id);
            if id.wants_tx(CarPlayStartSession::PACKET_ID) {
                if self.rejected_start_session {
                    return Err(CsmSessionError::Session(
                        "Accessory still advertises CarPlayStartSession after rejection".into(),
                    ));
                }
                let rejection = IdentificationRejected {
                    messages_sent_by_accessory: rejected_ids(&id.messages_sent_by_accessory, &[CarPlayStartSession::PACKET_ID]),
                    messages_received_from_device: rejected_ids(&id.messages_received_from_device, &[CarPlayAvailability::PACKET_ID]),
                    ..Default::default()
                };
                println!("[iphone-probe] rejecting CarPlayStartSession to stay in non-CarPlay USB mode");
                self.send(&rejection, &handle)?;
                self.rejected_start_session = true;
                return Ok(());
            }

            self.rejected_start_session = false;
            self.send(&IdentificationAccepted::default(), &handle)?;

            if id.wants_rx(DeviceUUIDUpdate::PACKET_ID) {
                self.send(
                    &DeviceUUIDUpdate {
                        uuid: "869556BE-4CE7-4602-9EB9-023B2A1E86FE".into(),
                    },
                    &handle,
                )?;
            }
            if id.wants_rx(DeviceLanguageUpdate::PACKET_ID) {
                self.send(
                    &DeviceLanguageUpdate {
                        device_language: Some("en".into()),
                    },
                    &handle,
                )?;
            }
            if id.wants_rx(DeviceInformationUpdate::PACKET_ID) {
                self.send(
                    &DeviceInformationUpdate {
                        device_name: Some(DEVICE_DISPLAY_NAME.into()),
                    },
                    &handle,
                )?;
            }
            if id.wants_rx(DeviceTransportIdentifierNotification::PACKET_ID) {
                self.send(
                    &DeviceTransportIdentifierNotification {
                        usb_transport_identifier: Some("00008130000E044E384B1D3ADDDDDDD000BADCAD".into()),
                        bluetooth_transport_identifier: Some("aa:bb:cc:dd:ee:ff".into()),
                    },
                    &handle,
                )?;
            }
            if id.wants_rx(StartUSBDeviceModeAudio::PACKET_ID) {
                println!("[iphone-probe] accessory supports StartUSBDeviceModeAudio (0xDA00); sending request");
                self.send(&StartUSBDeviceModeAudio::default(), &handle)?;
            }

            if self.open_ea && !self.ea_started {
                if let Some(proto) = id
                    .supported_external_accessory_protocol
                    .iter()
                    .find(|p| p.external_accessory_protocol_name == CARLIFE_EA_PROTOCOL)
                {
                    // A native protocol refers to the USB host component, not an
                    // iAP2 session ID or USB interface number. Zero is valid.
                    if let Some(component) = proto.native_transport_component_identifier {
                        if id
                            .usb_host_transport_component
                            .as_ref()
                            .map(|host| host.transport_component_identifier)
                            != Some(component)
                        {
                            eprintln!("[iphone-probe] CarLife native transport {component} does not match USB host");
                            return Ok(());
                        }
                        #[cfg(feature = "output-carlife")]
                        {
                            #[cfg(test)]
                            let listener = match self.bridge_addr.as_deref() {
                                Some(addr) => NativeBridgeListener::bind_named(addr),
                                None => NativeBridgeListener::bind(),
                            };
                            #[cfg(not(test))]
                            let listener = NativeBridgeListener::bind();
                            let listener = listener.map_err(|error| format!("announce native CarLife session: {error}"))?;
                            let (tx, rx) = mpsc::unbounded_channel();
                            let start = self.start;
                            self._bridge_task = Some(catplay_util::spawn(run_bridge_actor(
                                listener,
                                handle.clone(),
                                rx,
                                start,
                            )));
                            self.bridge_tx = Some(tx);
                            self.ea_started = true;
                        }
                        println!("[iphone-probe] native CarLife USB component {component}, no EA00 required");
                        return Ok(());
                    }
                    if !id.wants_rx(StartExternalAccessoryProtocolSession::PACKET_ID) {
                        eprintln!("[iphone-probe] no native CarLife transport or EA00 support");
                        return Ok(());
                    }
                    let proto_id = proto.external_accessory_protocol_identifier;
                    println!(
                        "[iphone-probe] sending StartExternalAccessoryProtocolSession(proto_id={proto_id}, session_id=1) for {CARLIFE_EA_PROTOCOL}"
                    );
                    self.send(
                        &StartExternalAccessoryProtocolSession {
                            external_accessory_protocol_identifier: proto_id,
                            external_accessory_protocol_session_identifier: 1,
                        },
                        &handle,
                    )?;
                    self.ea_started = true;
                } else {
                    println!("[iphone-probe] --open-ea requested but {CARLIFE_EA_PROTOCOL} was not advertised");
                }
            }
        }

        if let Some(hid) = packet.cast::<StartHID>() {
            let map = parse_consumer_hid_descriptor(&hid.hid_report_descriptor.data);
            println!(
                "[iphone-probe] parsed StartHID id={} has_report_ids={} consumer_bits={:?}",
                hid.hid_component_identifier, map.has_report_ids, map.bits
            );
            self.hid_components.insert(
                hid.hid_component_identifier,
                HidComponentState {
                    map,
                    prev_reports: HashMap::new(),
                },
            );
        }

        if let Some(stop_hid) = packet.cast::<StopHID>() {
            self.hid_components.remove(&stop_hid.hid_component_identifier);
        }

        if let Some(report) = packet.cast::<AccessoryHIDReport>() {
            self.handle_hid_report(report);
        }

        if packet.cast::<StartMediaLibraryInformation>().is_some() {
            self.send(
                &MediaLibraryInformation {
                    media_library_information: vec![MediaLibraryInformationMediaLibraryInformation {
                        media_library_name: MEDIA_LIBRARY_NAME.into(),
                        media_library_unique_identifier: MEDIA_LIBRARY_UID.into(),
                        media_library_type: MediaLibraryType::LocalDeviceLibrary,
                    }],
                },
                &handle,
            )?;
        }

        if packet.cast::<StopMediaLibraryInformation>().is_some() {
            println!("[iphone-probe] StopMediaLibraryInformation received");
        }

        if let Some(req) = packet.cast::<StartMediaLibraryUpdates>() {
            let already_synced = req.last_known_media_library_revision.as_deref() == Some("1");
            self.send(
                &MediaLibraryUpdate {
                    media_library_unique_identifier: req.media_library_unique_identifier.clone(),
                    media_library_revision: Some("1".into()),
                    media_library_reset: if already_synced { CsmFlag::No } else { CsmFlag::Yes },
                    media_library_update_progress: Some(100),
                    play_all_songs_capable: Some(false),
                    ..MediaLibraryUpdate::default()
                },
                &handle,
            )?;
        }

        if packet.cast::<StopMediaLibraryUpdates>().is_some() {
            println!("[iphone-probe] StopMediaLibraryUpdates received");
        }

        if let Some(req) = packet.cast::<StartNowPlayingUpdates>() {
            println!("[iphone-probe] StartNowPlayingUpdates received");
            #[cfg(feature = "output-carlife")]
            if let Some(tx) = self.bridge_tx.as_ref() {
                let _ = tx.send(BridgeEvent::StartNowPlaying(req.clone()));
            } else {
                self.send(&minimal_now_playing(), &handle)?;
            }
            #[cfg(not(feature = "output-carlife"))]
            {
                let _ = req;
                self.send(&minimal_now_playing(), &handle)?;
            }
        }

        if packet.cast::<StopNowPlayingUpdates>().is_some() {
            println!("[iphone-probe] StopNowPlayingUpdates received");
            #[cfg(feature = "output-carlife")]
            if let Some(tx) = self.bridge_tx.as_ref() {
                let _ = tx.send(BridgeEvent::StopNowPlaying);
            }
        }

        if packet.cast::<PowerSourceUpdate>().is_some() {
            self.send(
                &PowerUpdate {
                    maximum_current_drawn_from_accessory: Some(1000),
                    ..PowerUpdate::default()
                },
                &handle,
            )?;
        }

        if packet.cast::<StartPowerUpdates>().is_some() {
            for update in [
                PowerUpdate {
                    maximum_current_drawn_from_accessory: Some(1000),
                    ..PowerUpdate::default()
                },
                PowerUpdate {
                    device_battery_will_charge_if_power_is_present: Some(true),
                    ..PowerUpdate::default()
                },
                PowerUpdate {
                    is_external_charger_connected: Some(true),
                    ..PowerUpdate::default()
                },
                PowerUpdate {
                    battery_charging_state: Some(BatteryChargingState::Charging),
                    ..PowerUpdate::default()
                },
                PowerUpdate {
                    battery_charge_level: Some(98),
                    ..PowerUpdate::default()
                },
            ] {
                self.send(&update, &handle)?;
            }
        }

        if let Some(request) = packet.cast::<StartCommunicationsUpdates>() {
            self.send(
                &CommunicationsUpdate {
                    signal_strength: request
                        .signal_strength
                        .then_some(CommunicationsUpdateSignalStrength::Value5Bars),
                    registration_status: request
                        .registration_status
                        .then_some(CommunicationsUpdateRegistrationStatus::RegisteredHome),
                    airplane_mode_status: request.airplane_mode_status.then_some(false),
                    carrier_name: request.carrier_name.then_some("Mobile".into()),
                    cellular_supported: request.cellular_supported.then_some(true),
                    telephony_enabled: request.telephony_enabled.then_some(true),
                    face_time_audio_enabled: request.face_time_audio_enabled.then_some(false),
                    face_time_video_enabled: request.face_time_video_enabled.then_some(false),
                    mute_status: request.mute_status.then_some(false),
                    current_call_count: request.current_call_count.then_some(0),
                    new_voicemail_count: request.new_voicemail_count.then_some(0),
                    initiate_call_available: request.initiate_call_available.then_some(false),
                    end_and_accept_available: request.end_and_accept_available.then_some(false),
                    hold_and_accept_available: request.hold_and_accept_available.then_some(false),
                    swap_available: request.swap_available.then_some(false),
                    merge_available: request.merge_available.then_some(false),
                    hold_available: request.hold_available.then_some(false),
                },
                &handle,
            )?;
        }

        if packet.cast::<StartCallStateUpdates>().is_some() {
            self.send(&CallStateUpdate::default(), &handle)?;
        }

        if packet.cast::<StartListUpdates>().is_some() {
            self.send(
                &ListUpdate {
                    recents_list_available: Some(true),
                    recents_list_count: Some(0),
                    ..ListUpdate::default()
                },
                &handle,
            )?;
        }

        if let Some(cpss) = CarPlayStartSession::cast(&packet) {
            println!("[iphone-probe] unexpected CarPlayStartSession: {cpss:?}");
        }

        Ok(())
    }
}

pub async fn run_iphone_probe(args: Vec<String>) -> Result<(), String> {
    let mut udc: Option<String> = None;
    let mut open_ea = false;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--udc" => {
                let value = iter.next().ok_or("--udc requires a value")?;
                udc = Some(value);
            }
            "--open-ea" => open_ea = true,
            other => return Err(format!("unknown --probe-iphone-ea argument: {other}")),
        }
    }

    println!("[iphone-probe] starting (udc={udc:?}, open_ea={open_ea}); press Ctrl-C to stop");
    let mut gadget = CarPlayPhoneGadget::new_with_csm(udc.as_deref(), "probe", false, move || ProbeIap2Session::new(open_ea))
        .map_err(|err| format!("failed to initialize CarPlayPhoneGadget: {err}"))?;

    let ctrl_c = tokio::signal::ctrl_c();
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|err| format!("failed to install SIGTERM handler: {err}"))?;
    let shutdown_sig = async {
        let term = sigterm.recv();
        pin_mut!(ctrl_c);
        pin_mut!(term);
        match select(ctrl_c, term).await {
            Either::Left((res, _)) => {
                if let Err(err) = res {
                    eprintln!("[iphone-probe] failed waiting for Ctrl-C: {err}");
                }
            }
            Either::Right(_) => {}
        }
    };
    pin_mut!(shutdown_sig);
    let mut last_state: Option<Result<CarPlayPhoneGadgetStatus, _>> = None;

    loop {
        gadget
            .reconcile()
            .await
            .map_err(|()| "failed to reconcile iPhone gadget")?;
        let current = gadget.state().clone();
        if last_state.as_ref() != Some(&current) {
            println!("[iphone-probe] state -> {current:?}");
            last_state = Some(current);
        }

        let sleep_fut = gadget.sleep();
        pin_mut!(sleep_fut);
        match select(sleep_fut, &mut shutdown_sig).await {
            Either::Left(_) => {}
            Either::Right(_) => break,
        }
    }

    println!("[iphone-probe] shutting down gadget");
    gadget.shutdown().await;
    Ok(())
}

#[cfg(test)]
#[path = "iphone_probe_tests.rs"]
mod tests;
