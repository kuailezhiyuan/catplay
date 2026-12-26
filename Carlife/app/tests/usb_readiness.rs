use super::*;
use crate::carlife_output::native_bridge::NativeBridgeListener;
use crate::{config::Config, monitor::Monitor, proxy_rpc::car_manager::CarManager};
use catplay_carplay::carplay_rx::sink::AirPlayServerShared;
use openlife_md::{
    Chunk, frame, service as id,
    transport::{Receiver, Sender, Transport},
};
use std::{
    fs::File,
    os::{fd::OwnedFd, unix::net::UnixStream},
};
use tokio::{io::AsyncReadExt, time::timeout};

struct Probe {
    attempts: usize,
    error: i32,
}
impl io::Write for Probe {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        assert!(data.is_empty());
        self.attempts += 1;
        Err(io::Error::from_raw_os_error(self.error))
    }
    fn flush(&mut self) -> io::Result<()> {
        unreachable!()
    }
}

#[tokio::test]
async fn offline_wait_outlasts_openlife_probe_is_cancellable_and_propagates_real_errors() {
    let mut device = Probe {
        attempts: 0,
        error: libc::ENODEV,
    };
    assert!(
        timeout(Duration::from_millis(3100), wait_for_aoa(&mut device))
            .await
            .is_err()
    );
    assert!((2..=32).contains(&device.attempts));
    device.error = libc::EIO;
    assert_eq!(wait_for_aoa(device).await.unwrap_err().raw_os_error(), Some(libc::EIO));
}

#[tokio::test]
async fn same_descriptor_keeps_the_first_frame_and_idle_heartbeat() {
    use openlife_md::transport::Multiplexed;
    let link = CarManager::new(Config::default());
    let host = Host {
        native_usb: false,
        link,
        monitor: Monitor::new(crate::diagnostics::Diagnostics::new()),
        shared: AirPlayServerShared::new(),
    };
    let (md, hu) = UnixStream::pair().unwrap();
    hu.set_nonblocking(true).unwrap();
    let (mut rx, mut tx) = Multiplexed(tokio::net::UnixStream::from_std(hu).unwrap()).split();
    let device = File::from(OwnedFd::from(md));
    wait_for_aoa(&device).await.unwrap();
    let session = host.run_transport(openlife_usb::Accessory::from_file(device).unwrap());
    tokio::pin!(session);
    let verify = async {
        let heartbeat = rx.recv().await.unwrap().unwrap();
        assert_eq!(
            frame::decode(heartbeat.channel, &heartbeat.body)
                .unwrap()
                .service_type,
            id::VIDEO_HEARTBEAT
        );
        tx.send(Chunk {
            channel: 1,
            body: frame::encode(1, id::HU_PROTOCOL_VERSION, 0, &[8, 2, 16, 0]),
        })
        .await
        .unwrap();
        for expected in [id::MATCH_STATUS, id::FOREGROUND, id::SCREEN_ON, id::MD_INFO] {
            let reply = rx.recv().await.unwrap().unwrap();
            assert_eq!(
                frame::decode(reply.channel, &reply.body)
                    .unwrap()
                    .service_type,
                expected
            );
        }
    };
    tokio::select! {
        result = &mut session => panic!("USB session ended early: {result:?}"),
        result = timeout(Duration::from_secs(4), verify) => result.unwrap(),
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_file_write_reaches_the_driver_even_for_an_empty_slice() {
    let device = OpenOptions::new().write(true).open("/dev/full").unwrap();
    assert_eq!(wait_for_aoa(&device).await.unwrap_err().raw_os_error(), Some(libc::ENOSPC));
}

#[tokio::test]
async fn native_readiness_follows_iap2_session_and_app_restart() {
    assert!(
        timeout(Duration::from_millis(120), wait_for_native_session())
            .await
            .is_err()
    );
    let listener = NativeBridgeListener::bind().unwrap();
    let connect_and_accept = || async {
        let (client, server) = tokio::try_join!(
            timeout(Duration::from_secs(1), wait_for_native_session()),
            timeout(Duration::from_secs(1), listener.accept()),
        )
        .unwrap();
        (client.unwrap(), server.unwrap())
    };
    let (first, first_server) = connect_and_accept().await;
    drop(first);
    drop(first_server);
    let (mut second, second_server) = connect_and_accept().await;
    assert!(
        timeout(Duration::from_millis(20), second.read(&mut [0]))
            .await
            .is_err()
    );
    drop(second_server);
    drop(listener);
    assert_eq!(
        timeout(Duration::from_secs(1), second.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert!(
        timeout(Duration::from_millis(120), wait_for_native_session())
            .await
            .is_err()
    );
}
