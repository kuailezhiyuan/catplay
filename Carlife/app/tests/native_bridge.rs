use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::time::timeout;

fn unique_addr(label: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("\0p2l.carlife.test.{label}.{}.{id}", std::process::id())
}

#[tokio::test]
async fn ndjson_round_trip_both_directions_and_eof_on_server_drop() {
    let addr = unique_addr("roundtrip");
    let listener = NativeBridgeListener::bind_named(&addr).unwrap();
    let (stream, accepted) = tokio::try_join!(
        timeout(Duration::from_secs(1), UnixStream::connect(&addr)),
        timeout(Duration::from_secs(1), listener.accept()),
    )
    .unwrap();
    let (mut client_rx, mut client_tx) = split_client(stream.unwrap());
    let (mut server_rx, mut server_tx) = accepted.unwrap();

    let sample = AppToProbe::NowPlaying(NativeNowPlaying {
        pid: Some(42),
        title: Some("晴天".into()),
        artist: Some("Jay".into()),
        album: Some("Ye Hui Mei".into()),
        app_name: Some("Music".into()),
        app_bundle_id: Some("com.apple.Music".into()),
        duration_ms: Some(269_000),
        elapsed_ms: Some(12_345),
        playback_status: NativePlaybackStatus::Playing,
        playback_speed: 100,
        alsa_active: true,
    });
    client_tx.send(&sample).await.unwrap();
    let received = timeout(Duration::from_secs(1), server_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received, Some(sample));

    server_tx
        .send(&ProbeToApp::MediaKey {
            key: NativeMediaKey::Next,
        })
        .await
        .unwrap();
    let media_key = timeout(Duration::from_secs(1), client_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        media_key,
        Some(ProbeToApp::MediaKey {
            key: NativeMediaKey::Next,
        })
    );

    let artwork = AppToProbe::Artwork {
        seq: 7,
        path: Some(NATIVE_ARTWORK_PATH.into()),
    };
    client_tx.send(&artwork).await.unwrap();
    let got_artwork = timeout(Duration::from_secs(1), server_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got_artwork, Some(artwork));

    let cleared = AppToProbe::Artwork { seq: 8, path: None };
    client_tx.send(&cleared).await.unwrap();
    let got_cleared = timeout(Duration::from_secs(1), server_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got_cleared, Some(cleared));

    drop(server_tx);
    drop(listener);
    let eof = timeout(Duration::from_secs(1), client_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(eof, None);
}
