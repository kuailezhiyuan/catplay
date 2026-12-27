use super::{
    native_bridge::{self, AppToProbe, NativeMediaKey, ProbeToApp},
    session::Host,
};
use crate::{AppResult, config::CarLifeTransport};
use std::{fs::OpenOptions, io, time::Duration};
use tokio::{net::UnixStream, sync::mpsc};

// Linux abstract socket. Only control signals and the lifetime of the identified
// iAP2 session cross this boundary. USB data goes straight between the app and the HU.
const NATIVE_SESSION: &str = native_bridge::NATIVE_SESSION;

async fn wait_for_native_session() -> io::Result<UnixStream> {
    let mut waiting = false;
    loop {
        match UnixStream::connect(NATIVE_SESSION).await {
            Ok(session) => return Ok(session),
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                if !waiting {
                    log::info!("CarLife waiting for iAP2 native protocol identification: {error}");
                    waiting = true;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

fn accessory_number(name: &str) -> AppResult<u8> {
    let path = format!("/sys/class/iphone/probe/iap2_accessory/{name}");
    let value = std::fs::read_to_string(&path).map_err(|error| format!("read {path}: {error}"))?;
    Ok(value
        .trim()
        .parse()
        .map_err(|error| format!("parse {path}: {error}"))?)
}

async fn wait_for_aoa(mut device: impl io::Write) -> io::Result<()> {
    // P2L acc_write_io checks online before count. A zero-byte write queues no USB request.
    let mut waiting = false;
    loop {
        match device.write(&[]) {
            Ok(_) => return Ok(()),
            Err(error) if error.raw_os_error() == Some(libc::ENODEV) => {
                if !waiting {
                    log::info!("CarLife USB waiting for AOA on /dev/usb_accessory: {error}");
                    waiting = true;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

impl Host {
    pub(crate) async fn serve(&self, retry: bool) -> AppResult<()> {
        if retry {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let config = self.link.config();
        match config.carlife_transport {
            CarLifeTransport::Usb if self.native_usb => {
                let session = wait_for_native_session().await?;
                let (mut bridge_rx, mut bridge_tx) = native_bridge::split_client(session);
                let (out_tx, mut out_rx) = mpsc::unbounded_channel::<AppToProbe>();
                // Ch3 has no USB audio actor. Keep its existing immediate key forwarding.
                if !self.link.native_usb() {
                    bridge_tx.send(&AppToProbe::MediaKeysPassthrough).await?;
                }
                let _bridge_guard = self.link.attach_native_bridge(out_tx);
                let bus = accessory_number("busnum")?;
                let address = accessory_number("devnum")?;
                let transport = super::native_usb::open(bus, address).await?;
                self.monitor
                    .emit(serde_json::json!({"event":"native_usb_open","bus":bus,"address":address}));
                let bridge_loop = async {
                    loop {
                        tokio::select! {
                            incoming = bridge_rx.recv() => {
                                match incoming? {
                                    None => return Ok::<(), io::Error>(()),
                                    Some(ProbeToApp::MediaKey { key }) => {
                                        let command = match key {
                                            NativeMediaKey::Play => openlife_md::Command::Play,
                                            NativeMediaKey::Pause => openlife_md::Command::Pause,
                                            NativeMediaKey::PlayPause => openlife_md::Command::PlayPause,
                                            NativeMediaKey::Next => openlife_md::Command::Next,
                                            NativeMediaKey::Prev => openlife_md::Command::Prev,
                                        };
                                        self.link.route_iap2_media_key(&self.shared, command);
                                    }
                                }
                            }
                            Some(msg) = out_rx.recv(), if self.link.native_usb() => {
                                bridge_tx.send(&msg).await?;
                            }
                        }
                    }
                };
                tokio::select! {
                    result = self.run_transport(transport) => result,
                    closed = bridge_loop => {
                        closed?;
                        Err("native CarLife iAP2 session ended".into())
                    }
                }
            }
            CarLifeTransport::Usb => {
                let device = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open("/dev/usb_accessory")?;
                wait_for_aoa(&device).await?;
                log::info!("CarLife USB accessory online, starting OpenLife");
                self.run_transport(openlife_usb::Accessory::from_file(device)?)
                    .await
            }
            CarLifeTransport::TcpListen => {
                let listeners = openlife_tcp::Listeners::bind(openlife_tcp::default_addresses(config.carlife_tcp_bind)).await?;
                log::info!("CarLife TCP listening on {} (seven channel ports)", config.carlife_tcp_bind);
                self.run_transport(listeners.accept(Duration::from_secs(5)).await?)
                    .await
            }
        }
    }
}
#[cfg(test)]
#[path = "../../tests/usb_readiness.rs"]
mod tests;
