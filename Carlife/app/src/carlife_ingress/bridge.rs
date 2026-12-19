//! Each wireless connection owns one HU, its pending frames and its command queue.
//! Keep polling the HU during takeover and both directions during confirmed writes.
use super::AttemptState;
use crate::AppResult;
use openlife_hu::{BtFeatureConfig, Command, Config, Event, HandshakeDialect, probe::ProbeProgress};
use openlife_md::{
    Chunk, DeviceInfo, InputEvent, Message, NativeError, NativeSession, PackedTouch, SessionHandle, VideoEncoderInfo, frame,
    input::KEY_VR_STOP,
    proto,
    service::*,
    transport::{Receiver, Sender, Transport, WriteCompletion},
};
use std::{io, net::Ipv4Addr, pin::pin, sync::Arc, time::Duration};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
    time::{Instant, sleep, sleep_until, timeout_at},
};

const STARTUP: Duration = Duration::from_secs(20);
const QUEUE_FRAMES: usize = 64;
const QUEUE_BYTES: usize = 512 * 1024;

pub(crate) trait Projection: Send + Sync {
    fn acquired(&self, commands: mpsc::Sender<Command>) -> AppResult<()>;
    fn video_sink(&self) -> impl FnMut(u32, Vec<u8>) + Send;
    fn stopped(&self);
}

fn config(video: VideoEncoderInfo, version: (i32, i32), progress: Arc<ProbeProgress>) -> Config {
    Config {
        dialect: HandshakeDialect::Standard,
        version,
        probe: Some(progress),
        strict_auth: true,
        device: DeviceInfo {
            os: "Linux".into(),
            brand: "lycarplay".into(),
            model: "CatPlay P2L".into(),
            release: env!("CARGO_PKG_VERSION").into(),
            ..Default::default()
        },
        video,
        features: vec![
            ("CONNECT_TYPE".into(), 5),
            ("MULTI_TOUCH".into(), 1),
            ("I_FRAME_INTERVAL".into(), 300),
            ("CONTENT_ENCRYPTION".into(), 0),
        ],
        bt_features: Some(BtFeatureConfig {
            audio_support: false,
            name: "CatPlay P2L".into(),
            mac: "".into(),
        }),
        ..Config::default()
    }
}

type Failure = Box<dyn std::error::Error + Send + Sync>;
type Pending = (Message, OwnedSemaphorePermit);

fn enqueue(frames: &mpsc::Sender<Pending>, bytes: &Arc<Semaphore>, message: Message) -> AppResult<()> {
    let service = message.service_type;
    let channel = service >> 16;
    // HU handles the handshake. Its Control events also include subscription
    // replies, video acknowledgements and traffic outside Native's lanes.
    if !matches!(channel, frame::CMD | frame::MEDIA | frame::TTS | frame::VR)
        || frame::from_car(service)
        || matches!(
            service,
            MD_INFO
                | CAR_DATA_SUBSCRIBE
                | CAR_DATA_SUBSCRIBE_START
                | CAR_DATA_SUBSCRIBE_STOP
                | DATA_SUBSCRIBE_DONE
                | GO_TO_FOREGROUND_RESPONSE
                | VIDEO_ENCODER_FRAME_RATE_CHANGE_DONE
                | VIDEO_ENCODER_JPEG_ACK
        )
    {
        return Ok(());
    }
    if service == MD_EXIT {
        return Err("Android ended the CarLife session".into());
    }
    let size = message.body.len() + frame::head_len(channel);
    let permit = bytes
        .clone()
        .try_acquire_many_owned(size as u32)
        .map_err(|e| format!("Android -> Native Ch{channel} {service:#x} byte limit: {e}"))?;
    frames
        .try_send((message, permit))
        .map_err(|e| format!("Android -> Native Ch{channel} {service:#x} queue: {e}"))?;
    Ok(())
}

// OpenLife owns both halves while run() is polled. Dropping that future
// returns them synchronously, even if a write confirmation is still pending.
// Keep the reader alive until Ch6 finishes: it owns the TCP supervisor.
struct HuHalf<T>(Option<(T, oneshot::Sender<T>)>);

impl<T> HuHalf<T> {
    fn new(io: T) -> (Self, oneshot::Receiver<T>) {
        let (tx, rx) = oneshot::channel();
        (Self(Some((io, tx))), rx)
    }

    fn io(&mut self) -> &mut T {
        &mut self.0.as_mut().unwrap().0
    }
}

impl<T> Drop for HuHalf<T> {
    fn drop(&mut self) {
        let (io, sender) = self.0.take().unwrap();
        if sender.send(io).is_err() {
            log::debug!("CarLife relay already dropped while returning HU transport");
        }
    }
}

struct CheckedConnection(HuHalf<openlife_tcp::TcpReceiver>, HuHalf<PhoneWriter>);

impl Transport for CheckedConnection {
    type Rx = HuHalf<openlife_tcp::TcpReceiver>;
    type Tx = HuHalf<PhoneWriter>;

    fn split(self) -> (Self::Rx, Self::Tx) {
        (self.0, self.1)
    }
}

// HU marks even an undecodable MATCH_STATUS as a rejection. Keep invalid
// responses out of its probe so only an explicit zero permits a downgrade.
impl Receiver for HuHalf<openlife_tcp::TcpReceiver> {
    async fn recv(&mut self) -> io::Result<Option<Chunk>> {
        let Some(chunk) = self.io().recv().await? else {
            return Ok(None);
        };
        if chunk.channel == frame::CMD {
            let msg = frame::decode_ref(frame::CMD, &chunk.body).expect("TCP inner frame");
            if msg.service_type == MATCH_STATUS && !matches!(proto::decode_protocol_version_match_status(msg.body), Some(0 | proto::MATCH))
            {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid Android MATCH_STATUS"));
            }
        }
        Ok(Some(chunk))
    }
}

struct PhoneWriter {
    tx: openlife_tcp::TcpSender,
    pending_input: Option<WriteCompletion>,
    touch: Option<PackedTouch>,
    voice: bool,
}

impl Sender for HuHalf<PhoneWriter> {
    async fn send(&mut self, chunk: Chunk) -> io::Result<()> {
        self.send_confirmed(chunk).await
    }

    async fn send_confirmed(&mut self, chunk: Chunk) -> io::Result<()> {
        let wire = self.io();
        if chunk.channel != frame::TOUCH {
            return wire.tx.send_confirmed(chunk).await;
        }
        let msg = frame::decode_ref(frame::TOUCH, &chunk.body).expect("HU input frame");
        let event = InputEvent::decode(msg.service_type, msg.body).expect("HU encoded input");
        let done = wire.tx.start_confirmed(chunk).await?;
        if let Some(pressed) = event.voice_key() {
            wire.voice = pressed;
        } else if let InputEvent::Packed(packet) = event {
            wire.touch = (!matches!(packet.action(), 1 | 3)).then_some(packet);
        }
        // A release can be queued but still unwritten when the HU is dropped.
        let result = wire.pending_input.insert(done).await;
        wire.pending_input = None;
        result
    }
}

impl PhoneWriter {
    async fn finish_input(mut self) -> io::Result<()> {
        if let Some(done) = self.pending_input {
            done.await?;
        }
        let cancel = self.touch.map(|touch| {
            let mut points = touch.points().to_vec();
            if touch.action() & 255 == 6 {
                points.remove((touch.action() >> 8) as usize);
            }
            InputEvent::Packed(PackedTouch::new(3, points).expect("active touch"))
        });
        let stop = self.voice.then_some(InputEvent::Key(KEY_VR_STOP));
        for event in [cancel, stop].into_iter().flatten() {
            self.tx
                .send_confirmed(Chunk {
                    channel: frame::TOUCH,
                    body: frame::encode(frame::TOUCH, event.service_type(), 0, &event.encode()),
                })
                .await?;
        }
        Ok(())
    }
}

async fn to_car(mut frames: mpsc::Receiver<Pending>, tx: &mut impl Sender) -> AppResult<()> {
    while let Some((message, _permit)) = frames.recv().await {
        let service = message.service_type;
        let channel = service >> 16;
        let body = frame::encode(channel, service, message.timestamp_ms.unwrap_or(0), &message.body);
        tx.send_confirmed(Chunk { channel, body })
            .await
            .map_err(|e| format!("Android -> Native Ch{channel} {service:#x}: {e:?}"))?;
    }
    Err("Android frame queue closed".into())
}

async fn to_phone(rx: &mut impl Receiver, commands: mpsc::Sender<Command>) -> AppResult<()> {
    while let Some(chunk) = rx.recv().await? {
        let slot = commands.reserve().await.map_err(|error| {
            let channel = chunk.channel;
            let service = frame::decode_ref(channel, &chunk.body)
                .expect("Native inner frame")
                .service_type;
            format!("Native -> Android Ch{channel} {service:#x}: {error}")
        })?;
        slot.send(Command::RawFrame(chunk));
    }
    Err("Native receive stream closed".into())
}

async fn cancelled(state: &mut watch::Receiver<AttemptState>) -> AppResult<()> {
    state.wait_for(|s| *s != AttemptState::Running).await?;
    Ok(())
}

async fn release(native: NativeSession, round: u64, result: AppResult<()>) -> AppResult<()> {
    if let Err(error) = &result {
        log::warn!("CarLife round {round} relay stopped: {error:?}");
    }
    native.release().await?;
    log::info!("CarLife round {round} Native released");
    result
}

fn phone_events(
    projection: &impl Projection,
    ready: oneshot::Sender<VideoEncoderInfo>,
    failure: oneshot::Sender<Failure>,
    tx: mpsc::Sender<Pending>,
) -> impl FnMut(Event) {
    let mut video_sink = projection.video_sink();
    let mut ready = Some(ready);
    let mut failure = Some(failure);
    let bytes = Arc::new(Semaphore::new(QUEUE_BYTES));
    move |event| match event {
        // A terminal event can precede a queued IDR in the same HU poll.
        _ if failure.is_none() => (),
        Event::Video { timestamp_ms, data } => video_sink(timestamp_ms, data),
        Event::Ready { video, .. } => ready
            .take()
            .expect("one HU Ready")
            .send(video)
            .expect("waiting for HU Ready"),
        Event::Audio(message) | Event::Control(message) => {
            if let Err(error) = enqueue(&tx, &bytes, message) {
                failure
                    .take()
                    .unwrap()
                    .send(error)
                    .expect("HU failure receiver alive");
            }
        }
    }
}

async fn relay(
    round: u64,
    transport: openlife_tcp::Connection,
    config: Config,
    handle: &SessionHandle,
    projection: &impl Projection,
    mut state: watch::Receiver<AttemptState>,
    deadline: Instant,
) -> AppResult<()> {
    let requested = config.video;
    let (commands, rx) = mpsc::channel(32);
    let (tx, frames) = mpsc::channel(QUEUE_FRAMES);
    let (ready, video) = oneshot::channel();
    let (failure, failed) = oneshot::channel::<Failure>();
    let (reader, writer) = transport.split();
    let (reader, keep_reader) = HuHalf::new(reader);
    let (writer, mut returned_writer) = HuHalf::new(PhoneWriter {
        tx: writer,
        pending_input: None,
        touch: None,
        voice: false,
    });
    let hu = openlife_hu::run(
        CheckedConnection(reader, writer),
        config,
        rx,
        phone_events(projection, ready, failure, tx),
    );
    let mut phone = Box::pin(async move {
        tokio::select! {
            biased;
            result = hu => {
                result.map_err(|error| format!("Android HU: {error:?}"))?;
                Err("Android HU disconnected".into())
            }
            error = failed => Err(error?),
        }
    });
    let mut cancel = pin!(cancelled(&mut state));
    let mut startup_end = async || {
        tokio::select! {
            biased;
            result = &mut cancel => result,
            result = &mut phone => result,
            _ = sleep_until(deadline) => Err("Android CarLife startup timed out".into()),
        }
    };
    let video = tokio::select! {
        biased;
        result = startup_end() => return result,
        ready = video => ready?,
    };
    if video.width != requested.width || video.height != requested.height || video.frame_rate > requested.frame_rate {
        return Err(format!("Android video {video:?} incompatible with car {requested:?}").into());
    }

    let mut native = loop {
        // Poll the single request first. If the phone stops while MD is
        // deciding, close TCP and collect that reply without retrying.
        let mut request = pin!(handle.acquire_native());
        let stopped = tokio::select! {
            biased;
            granted = &mut request => match granted {
                Ok(native) => break native,
                Err(error @ (NativeError::NotReady | NativeError::Busy)) => {
                    log::debug!("CarLife round {round} waiting for Native: {error:?}");
                    tokio::select! {
                        biased;
                        result = startup_end() => return result,
                        _ = sleep(Duration::from_millis(50)) => continue,
                    }
                }
                Err(error) => return Err(error.into()),
            },
            result = startup_end() => result,
        };
        projection.stopped();
        drop(phone);
        drop((keep_reader, returned_writer));
        return match request.await {
            Ok(native) => release(native, round, stopped).await,
            Err(error @ (NativeError::Busy | NativeError::NotReady)) => {
                log::debug!("CarLife round {round} stopped before takeover: {error:?}");
                stopped
            }
            Err(error) => {
                log::error!("CarLife round {round} Native takeover failed after {stopped:?}: {error:?}");
                Err(error.into())
            }
        };
    };

    let (result, finish_input) = tokio::select! {
        biased;
        stopped = &mut cancel => (stopped, true),
        result = &mut phone => (result, false),
        result = async {
            // A late MD grant must still be released, even if it and the
            // startup timeout became ready in the same scheduler turn.
            if Instant::now() >= deadline {
                return Err("Android CarLife startup timed out".into());
            }
            projection.acquired(commands.clone())?;
            let (rx, tx) = native.io();
            tokio::select! {
                result = to_car(frames, tx) => result,
                result = to_phone(rx, commands) => result,
            }
        } => (result, false),
    };
    projection.stopped();
    drop(phone);
    if finish_input {
        let writer = returned_writer
            .try_recv()
            .expect("HU dropped before Ch6 release");
        match tokio::time::timeout(Duration::from_millis(200), writer.finish_input()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => log::warn!("CarLife round {round} Ch6 release failed: {error:?}"),
            Err(error) => log::warn!("CarLife round {round} Ch6 release timed out: {error:?}"),
        }
    }
    drop((keep_reader, returned_writer));
    release(native, round, result).await
}

pub(crate) async fn run(
    round: u64,
    ip: Ipv4Addr,
    handle: SessionHandle,
    canvas: VideoEncoderInfo,
    projection: impl Projection,
    mut state: watch::Receiver<AttemptState>,
) -> AppResult<()> {
    let deadline = Instant::now() + STARTUP;
    let mut version = (4, 2);
    let mut older = [(4, 0), (3, 0), (2, 0)].into_iter();
    loop {
        let progress = Arc::new(ProbeProgress::default());
        let dial = openlife_tcp::connect_staged(
            openlife_tcp::default_addresses(ip.into()),
            Duration::from_secs(5),
            Duration::from_millis(100),
        );
        let transport = tokio::select! {
            biased;
            result = cancelled(&mut state) => return result,
            result = timeout_at(deadline, dial) => result??,
        };
        let config = config(canvas, version, progress.clone());
        let result = relay(round, transport, config, &handle, &projection, state.clone(), deadline).await;
        let evidence = progress.evidence();
        if evidence.version_matched || !evidence.version_rejected {
            return result;
        }
        let Some(next) = older.next() else { return result };
        log::warn!("CarLife round {round} Android rejected {version:?}: {result:?}, retrying {next:?}");
        version = next;
        tokio::select! {
            result = cancelled(&mut state) => return result,
            delay = timeout_at(deadline, sleep(Duration::from_millis(300))) => delay?,
        }
    }
}

#[cfg(test)]
#[path = "../../tests/bridge.rs"]
mod tests;
