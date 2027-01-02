//! CarLife over the head unit's External Accessory bulk interface.
use super::ea_framing;
use crate::AppResult;
use bytes::Bytes;
use openlife_md::{
    frame::{self, Chunk},
    transport::{Receiver, Sender, Transport, WriteStart},
};
use rusb::{DeviceHandle, Direction, TransferType, UsbContext};
use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
    thread,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, ReadBuf},
    sync::{Mutex, MutexGuard, mpsc, oneshot},
};

const PROTOCOL: &str = "com.baidu.CarLifeVehicleProtocol";
const TRANSFER: usize = 16 * 1024;
const READ_POLL: Duration = Duration::from_millis(100);
const WRITE_TIMEOUT: Duration = Duration::from_secs(1);

struct Claim {
    handle: DeviceHandle<rusb::Context>,
    interface: u8,
    // An immediate reconnect must wait for both workers and libusb close.
    _session: MutexGuard<'static, ()>,
}

impl Drop for Claim {
    fn drop(&mut self) {
        if let Err(error) = self.handle.release_interface(self.interface) {
            log::warn!("release CarLife USB interface {}: {error}", self.interface);
        }
    }
}

fn bulk_pair(endpoints: impl Iterator<Item = (TransferType, Direction, u8)>) -> Option<(u8, u8)> {
    let mut input = None;
    let mut output = None;
    for (kind, direction, address) in endpoints {
        if kind == TransferType::Bulk {
            match direction {
                Direction::In => input = Some(address),
                Direction::Out => output = Some(address),
            }
        }
    }
    Some((input?, output?))
}

pub(super) async fn open(bus: u8, address: u8) -> AppResult<impl Transport> {
    static SESSION: Mutex<()> = Mutex::const_new(());
    let session = SESSION.lock().await;
    let result = tokio::task::spawn_blocking(move || connect(bus, address, session)).await?;
    result.map_err(|error| format!("open CarLife USB {bus}:{address}: {error}").into())
}

fn connect(bus: u8, address: u8, session: MutexGuard<'static, ()>) -> AppResult<NativeUsb> {
    let device = rusb::Context::new()?
        .devices()?
        .iter()
        .find(|device| device.bus_number() == bus && device.address() == address)
        .ok_or("device not found")?;
    let config = device.active_config_descriptor()?;
    let handle = device.open()?;
    for alt in config
        .interfaces()
        .flat_map(|interface| interface.descriptors())
    {
        if (alt.class_code(), alt.sub_class_code(), alt.protocol_code()) != (0xff, 0xf0, 1) {
            continue;
        }
        let Some(index) = alt.description_string_index() else {
            continue;
        };
        let endpoints = alt
            .endpoint_descriptors()
            .map(|ep| (ep.transfer_type(), ep.direction(), ep.address()));
        let Some((input, output)) = bulk_pair(endpoints) else {
            continue;
        };
        let name = handle
            .read_string_descriptor_ascii(index)
            .map_err(|error| format!("read interface string {index}: {error}"))?;
        if name != PROTOCOL {
            continue;
        }

        let interface = alt.interface_number();
        let setting = alt.setting_number();
        handle
            .claim_interface(interface)
            .map_err(|error| format!("claim interface {interface}: {error}"))?;
        let reader = Arc::new(Claim {
            handle,
            interface,
            _session: session,
        });
        reader
            .handle
            .set_alternate_setting(interface, setting)
            .map_err(|error| format!("select interface {interface} alt {setting}: {error}"))?;
        println!("[CarLife] USB {bus}:{address} interface {interface} alt {setting} bulk IN {input:#04x} OUT {output:#04x}");
        let writer = reader.clone();
        return NativeUsb::start(
            move |buf| reader.handle.read_bulk(input, buf, READ_POLL),
            move |buf| writer.handle.write_bulk(output, buf, WRITE_TIMEOUT),
        )
        .map_err(Into::into);
    }
    Err(format!("no ff/f0/01 bulk interface for {PROTOCOL}").into())
}

struct NativeUsb(Rx, Tx);

impl Transport for NativeUsb {
    type Rx = Rx;
    type Tx = Tx;

    fn split(self) -> (Rx, Tx) {
        (self.0, self.1)
    }
}

impl NativeUsb {
    fn start(
        mut read: impl FnMut(&mut [u8]) -> rusb::Result<usize> + Send + 'static,
        mut write: impl FnMut(&[u8]) -> rusb::Result<usize> + Send + 'static,
    ) -> io::Result<Self> {
        let (incoming, packets) = mpsc::channel(4);
        thread::Builder::new()
            .name("carlife-usb-rx".into())
            .spawn(move || {
                // Always read a multiple of the endpoint packet size, even for a short header.
                let mut buf = vec![0; TRANSFER];
                let mut first = true;
                while !incoming.is_closed() {
                    let packet = match read(&mut buf) {
                        Ok(0) => continue, // USB zero-length packet
                        Ok(n) => {
                            if first {
                                println!(
                                    "[CarLife] first bulk IN {n} bytes, envelope {:02x?}",
                                    &buf[..n.min(frame::OUTER_HEAD)]
                                );
                                first = false;
                            }
                            Ok(Bytes::copy_from_slice(&buf[..n]))
                        }
                        Err(rusb::Error::Timeout) => {
                            log::trace!("CarLife USB bulk IN idle: {}", rusb::Error::Timeout);
                            continue;
                        }
                        Err(error) => Err(io::Error::other(format!("CarLife USB bulk IN: {error}"))),
                    };
                    let failed = packet.is_err();
                    if let Err(error) = incoming.blocking_send(packet) {
                        log::debug!("CarLife USB reader closed: {error}, transfer error: {:?}", error.0.as_ref().err());
                        break;
                    }
                    if failed {
                        break;
                    }
                }
            })?;

        let (writes, mut requests) = mpsc::channel::<WriteRequest>(1);
        thread::Builder::new()
            .name("carlife-usb-tx".into())
            .spawn(move || {
                while let Some(request) = requests.blocking_recv() {
                    let result = write_frame(&request.chunk, |buf| {
                        // Losing a waiter alone must not truncate a frame on a live lane.
                        if requests.is_closed() && request.complete.is_closed() {
                            return Err(rusb::Error::Interrupted);
                        }
                        write(buf)
                    });
                    let failed = result.is_err();
                    if let Err(result) = request.complete.send(result) {
                        log::debug!("CarLife USB write waiter closed: {result:?}");
                    }
                    if failed {
                        break; // A partial frame invalidates the stream.
                    }
                }
            })?;
        Ok(Self(
            Rx {
                packets,
                pending: Bytes::new(),
            },
            Tx(writes),
        ))
    }
}

struct Rx {
    packets: mpsc::Receiver<io::Result<Bytes>>,
    pending: Bytes,
}

impl AsyncRead for Rx {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, dst: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if self.pending.is_empty() && dst.remaining() > 0 {
            let Some(packet) = ready!(self.packets.poll_recv(cx)) else {
                return Poll::Ready(Ok(()));
            };
            self.pending = packet?;
        }
        let count = dst.remaining().min(self.pending.len());
        dst.put_slice(&self.pending.split_to(count));
        Poll::Ready(Ok(()))
    }
}

impl Receiver for Rx {
    async fn recv(&mut self) -> io::Result<Option<Chunk>> {
        let Some(mut chunk) = frame::read_chunk(self).await? else {
            return Ok(None);
        };
        ea_framing::decode(&mut chunk)?;
        frame::validate_inner(chunk.channel, &chunk.body)?;
        Ok(Some(chunk))
    }
}

struct WriteRequest {
    chunk: Chunk,
    complete: oneshot::Sender<io::Result<()>>,
}

struct Tx(mpsc::Sender<WriteRequest>);

impl Sender for Tx {
    async fn send(&mut self, chunk: Chunk) -> io::Result<()> {
        self.send_confirmed(chunk).await
    }

    async fn send_confirmed(&mut self, chunk: Chunk) -> io::Result<()> {
        self.start_confirmed(chunk).await?.wait().await
    }

    async fn start_confirmed(&mut self, mut chunk: Chunk) -> io::Result<WriteStart> {
        frame::validate_inner(chunk.channel, &chunk.body)?;
        ea_framing::encode(&mut chunk);
        let (complete, done) = oneshot::channel();
        self.0
            .send(WriteRequest { chunk, complete })
            .await
            .map_err(|error| io::Error::new(io::ErrorKind::BrokenPipe, format!("queue CarLife USB write: {error}")))?;
        Ok(WriteStart::Pending(Box::pin(async move {
            done.await
                .map_err(|error| io::Error::new(io::ErrorKind::BrokenPipe, format!("confirm CarLife USB write: {error}")))?
        })))
    }
}

fn write_frame(chunk: &Chunk, mut write: impl FnMut(&[u8]) -> rusb::Result<usize>) -> io::Result<()> {
    let header = frame::outer_head(chunk.channel, chunk.body.len());
    for mut bytes in [&header[..], &chunk.body] {
        while !bytes.is_empty() {
            let n =
                write(&bytes[..bytes.len().min(TRANSFER)]).map_err(|error| io::Error::other(format!("CarLife USB bulk OUT: {error}")))?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "CarLife USB bulk OUT made no progress"));
            }
            bytes = &bytes[n..];
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/native_usb.rs"]
mod tests;
