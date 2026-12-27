use super::*;
use catplay_iap2_client::{
    CsmRemote, CsmSessionCallbacks,
    tokio::{AsyncClient, AsyncClientStream},
};
use std::time::Duration;

async fn run_peer(server: bool, session: impl CsmSession, io: tokio::io::DuplexStream) {
    let remote = if server { CsmRemote::usb_gadget() } else { CsmRemote::usb_host() };
    let (client, drain) = AsyncClient::new(server, remote, Box::new(session));
    let mut stream = AsyncClientStream::new(client, drain, io);
    loop {
        stream.reconcile().await.unwrap();
        stream.sleep().await;
    }
}

// Exercise both link layers and the real CSM codec, with synthetic accessory data.
#[tokio::test]
async fn iphone_probe_handshake_over_duplex_stream() {
    handshake(608, 32, CARLIFE_EA_PROTOCOL, None).await;
}

#[tokio::test]
async fn iphone_probe_does_not_start_unrelated_protocol() {
    handshake(1280, 20, "com.example.other", None).await;
}

#[cfg(feature = "output-carlife")]
#[tokio::test]
async fn honda_native_protocol_does_not_send_ea00() {
    handshake(608, 32, CARLIFE_EA_PROTOCOL, Some(0)).await;
}

async fn handshake(cert_len: usize, challenge_len: usize, protocol: &str, native: Option<u16>) {
    let (phone, accessory) = tokio::io::duplex(4096);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let head_unit = CsmSessionCallbacks::new(
        async |_| Ok(()),
        move |packet, handle| {
            tx.send((packet, handle)).unwrap();
            async { Ok(()) }
        },
    );
    let check = async {
        let (request, hu) = rx.recv().await.unwrap();
        assert!(request.cast::<RequestAuthenticationCertificate>().is_some());
        hu.send(&AuthenticationCertificate {
            authentication_certificate: vec![0; cert_len].into(),
        })
        .unwrap();
        let (challenge, _) = rx.recv().await.unwrap();
        assert_eq!(
            challenge
                .cast::<RequestAuthenticationChallengeResponse>()
                .unwrap()
                .authentication_challenge
                .data
                .len(),
            challenge_len
        );
        hu.send(&AuthenticationResponse {
            authentication_response: vec![0; 64].into(),
        })
        .unwrap();
        let (packet, _) = rx.recv().await.unwrap();
        assert!(packet.cast::<AuthenticationSucceeded>().is_some(), "{packet:?}");
        let (packet, _) = rx.recv().await.unwrap();
        assert!(packet.cast::<StartIdentification>().is_some(), "{packet:?}");
        hu.send(&IdentificationInformation {
            name: "Test HU".into(),
            current_language: "zh".into(),
            supported_language: vec!["zh".into()],
            usb_host_transport_component: native.map(|_| USBHostTransportComponent {
                transport_component_identifier: 0,
                transport_component_name: "mnIAP2".into(),
                ..Default::default()
            }),
            messages_received_from_device: if native.is_some() {
                vec![MediaLibraryInformation::PACKET_ID, MediaLibraryUpdate::PACKET_ID, NowPlayingUpdate::PACKET_ID]
            } else {
                vec![StartUSBDeviceModeAudio::PACKET_ID, StartExternalAccessoryProtocolSession::PACKET_ID]
            }
            .into(),
            supported_external_accessory_protocol: vec![SupportedExternalAccessoryProtocol {
                external_accessory_protocol_identifier: 7,
                native_transport_component_identifier: native,
                external_accessory_protocol_name: protocol.into(),
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap();
        let (packet, _) = rx.recv().await.unwrap();
        assert!(packet.cast::<IdentificationAccepted>().is_some(), "{packet:?}");
        if native.is_none() {
            let (packet, _) = rx.recv().await.unwrap();
            assert!(packet.cast::<StartUSBDeviceModeAudio>().is_some(), "{packet:?}");
        }
        if native.is_some() {
            let _session = tokio::net::UnixStream::connect("\0p2l.carlife.native")
                .await
                .unwrap();
            hu.send(&RequestAppLaunch {
                app_bundle_id: "com.baidu.lbs.CarLife".into(),
                ..Default::default()
            })
            .unwrap();
            hu.send(&StartMediaLibraryInformation::default()).unwrap();
            let (packet, _) = rx.recv().await.unwrap();
            let info = packet.cast::<MediaLibraryInformation>().unwrap();
            assert_eq!(info.media_library_information.len(), 1);
            assert_eq!(info.media_library_information[0].media_library_unique_identifier, "1");
            assert_eq!(
                info.media_library_information[0].media_library_type,
                MediaLibraryType::LocalDeviceLibrary
            );
            hu.send(&StartMediaLibraryUpdates {
                media_library_unique_identifier: "1".into(),
                ..Default::default()
            })
            .unwrap();
            let (packet, _) = rx.recv().await.unwrap();
            let lib_update = packet.cast::<MediaLibraryUpdate>().unwrap();
            assert_eq!(lib_update.media_library_unique_identifier, "1");
            assert!(matches!(lib_update.media_library_reset, CsmFlag::Yes));
            assert_eq!(lib_update.media_library_update_progress, Some(100));
        } else if protocol == CARLIFE_EA_PROTOCOL {
            let (request, _) = rx.recv().await.unwrap();
            let ea = request
                .cast::<StartExternalAccessoryProtocolSession>()
                .unwrap();
            assert_eq!(ea.external_accessory_protocol_identifier, 7);
            assert_eq!(ea.external_accessory_protocol_session_identifier, 1);
            hu.send(&StatusExternalAccessoryProtocolSession {
                external_accessory_protocol_session_identifier: 1,
                ..Default::default()
            })
            .unwrap();
        }
        hu.send(&StartNowPlayingUpdates::default()).unwrap();
        let (packet, _) = rx.recv().await.unwrap();
        assert!(packet.cast::<NowPlayingUpdate>().is_some(), "{packet:?}");
    };
    tokio::select! {
        _ = run_peer(true, ProbeIap2Session::new(true), phone) => panic!("probe exited"),
        _ = run_peer(false, head_unit, accessory) => panic!("head unit exited"),
        _ = check => (),
        _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("iAP2 handshake timed out"),
    }
}

#[test]
fn consumer_hid_parser_handles_no_report_id_report_id_and_usage_ranges() {
    // No report ID: Play (0xB0), Pause (0xB1), Next (0xB5), Prev (0xB6), PlayPause (0xCD).
    let desc_no_id = [
        0x05, 0x0C, 0x09, 0x01, 0xA1, 0x01, 0x09, 0xB0, 0x09, 0xB1, 0x09, 0xB5, 0x09, 0xB6, 0x09, 0xCD, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01,
        0x95, 0x05, 0x81, 0x02, 0x95, 0x03, 0x81, 0x03, 0xC0,
    ];
    let map = parse_consumer_hid_descriptor(&desc_no_id);
    assert!(!map.has_report_ids);
    let mut prev = HashMap::new();
    assert_eq!(map.pressed_usages(&[0x01], &mut prev), vec![0x00B0]);
    assert_eq!(map.pressed_usages(&[0x01], &mut prev), Vec::<u16>::new());
    assert_eq!(map.pressed_usages(&[0x05], &mut prev), vec![0x00B5]);
    assert_eq!(map.pressed_usages(&[0x00], &mut prev), Vec::<u16>::new());

    // With report ID 0x02 and usage range 0xB5..=0xB7.
    let desc_with_id = [
        0x05, 0x0C, 0x09, 0x01, 0xA1, 0x01, 0x85, 0x02, 0x19, 0xB5, 0x29, 0xB7, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x03, 0x81, 0x02,
        0xC0,
    ];
    let map_id = parse_consumer_hid_descriptor(&desc_with_id);
    assert!(map_id.has_report_ids);
    let mut prev_id = HashMap::new();
    assert_eq!(map_id.pressed_usages(&[0x02, 0x02], &mut prev_id), vec![0x00B6]);
    assert_eq!(map_id.pressed_usages(&[0x01, 0x02], &mut prev_id), Vec::<u16>::new());
}

#[cfg(feature = "output-carlife")]
#[tokio::test]
async fn native_bridge_forwards_now_playing_and_respects_option_a_play_policy() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let addr = format!("\0p2l.carlife.probe.test.{}", std::process::id());
    let (phone, accessory) = tokio::io::duplex(4096);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let head_unit = CsmSessionCallbacks::new(
        async |_| Ok(()),
        move |packet, handle| {
            tx.send((packet, handle)).unwrap();
            async { Ok(()) }
        },
    );

    let check = async {
        let (request, hu) = rx.recv().await.unwrap();
        assert!(request.cast::<RequestAuthenticationCertificate>().is_some());
        hu.send(&AuthenticationCertificate {
            authentication_certificate: vec![0; 608].into(),
        })
        .unwrap();
        let _ = rx.recv().await.unwrap();
        hu.send(&AuthenticationResponse {
            authentication_response: vec![0; 64].into(),
        })
        .unwrap();
        let _ = rx.recv().await.unwrap(); // AuthenticationSucceeded
        let _ = rx.recv().await.unwrap(); // StartIdentification
        hu.send(&IdentificationInformation {
            name: "Honda Test".into(),
            current_language: "zh".into(),
            supported_language: vec!["zh".into()],
            usb_host_transport_component: Some(USBHostTransportComponent {
                transport_component_identifier: 0,
                transport_component_name: "mnIAP2".into(),
                ..Default::default()
            }),
            messages_received_from_device: vec![
                DeviceInformationUpdate::PACKET_ID,
                MediaLibraryInformation::PACKET_ID,
                NowPlayingUpdate::PACKET_ID,
            ]
            .into(),
            supported_external_accessory_protocol: vec![SupportedExternalAccessoryProtocol {
                external_accessory_protocol_identifier: 1,
                native_transport_component_identifier: Some(0),
                external_accessory_protocol_name: CARLIFE_EA_PROTOCOL.into(),
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap();
        let _ = rx.recv().await.unwrap(); // IdentificationAccepted
        let dev_info = rx.recv().await.unwrap().0;
        assert_eq!(
            dev_info.cast::<DeviceInformationUpdate>().unwrap().device_name.as_deref(),
            Some("LynxAir")
        );

        let desc = vec![
            0x05, 0x0C, 0x09, 0x01, 0xA1, 0x01, 0x09, 0xB0, 0x09, 0xB1, 0x09, 0xB5, 0x09, 0xB6, 0x09, 0xCD, 0x15, 0x00, 0x25, 0x01, 0x75,
            0x01, 0x95, 0x05, 0x81, 0x02, 0x95, 0x03, 0x81, 0x03, 0xC0,
        ];
        hu.send(&StartHID {
            hid_component_identifier: 0,
            vendor_identifier: 0x04DA,
            product_identifier: 0x1234,
            localized_keyboard_country_code: None,
            hid_report_descriptor: desc.into(),
        })
        .unwrap();
        // Mask strictly requests title + playback_status and omits artist + playback_speed.
        hu.send(&StartNowPlayingUpdates {
            media_item_attributes: Some(StartNowPlayingUpdatesMediaItemAttributes {
                media_item_title: CsmFlag::Yes,
                media_item_artist: CsmFlag::No,
                ..Default::default()
            }),
            playback_attributes: Some(StartNowPlayingUpdatesPlaybackAttributes {
                playback_status: CsmFlag::Yes,
                playback_speed: CsmFlag::No,
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        let initial = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .0;
        let initial_np = initial.cast::<NowPlayingUpdate>().unwrap();
        let initial_media = initial_np.media_item_attributes.as_ref().unwrap();
        let initial_playback = initial_np.playback_attributes.as_ref().unwrap();
        assert_eq!(initial_media.media_item_title.as_deref(), Some(""));
        assert_eq!(initial_media.media_item_artist, None);
        assert_eq!(initial_playback.playback_status, Some(PlaybackStatus::Stopped));
        assert_eq!(initial_playback.playback_speed, None);

        // Reproduce a cold start: the HU sends Play before even the local app has attached.
        hu.send(&AccessoryHIDReport {
            hid_component_identifier: 0,
            hid_report: vec![0x01, 0x00, 0x00, 0x00].into(),
        })
        .unwrap();
        let refreshed = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .0;
        assert!(refreshed.cast::<NowPlayingUpdate>().is_some());

        let stream = tokio::net::UnixStream::connect(&addr).await.unwrap();
        let (rd, mut wr) = stream.into_split();
        let mut lines = BufReader::new(rd).lines();

        let paused_payload = "{\"type\":\"now_playing\",\"pid\":98,\"title\":\"Waiting\",\"artist\":\"Artist\",\"album\":\"Album\",\"app_name\":\"Music\",\"app_bundle_id\":\"com.apple.Music\",\"duration_ms\":180000,\"elapsed_ms\":0,\"playback_status\":\"paused\",\"playback_speed\":0,\"alsa_active\":false}\n";
        wr.write_all(paused_payload.as_bytes()).await.unwrap();
        wr.flush().await.unwrap();
        let paused_pkt = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .0;
        let paused_np = paused_pkt.cast::<NowPlayingUpdate>().unwrap();
        assert_eq!(
            paused_np.playback_attributes.as_ref().unwrap().playback_status,
            Some(PlaybackStatus::Paused)
        );

        // The head unit has sent Play, but the phone has not entered RECORD yet.
        assert!(
            tokio::time::timeout(Duration::from_millis(40), lines.next_line())
                .await
                .is_err()
        );
        wr.write_all(b"{\"type\":\"phone_session\",\"ready\":true,\"playing\":false}\n")
            .await
            .unwrap();
        let play_key = tokio::time::timeout(Duration::from_secs(1), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(play_key.contains("\"key\":\"play\""), "{play_key}");

        // Release sends nothing; Next sends MediaKey::Next.
        hu.send(&AccessoryHIDReport {
            hid_component_identifier: 0,
            hid_report: vec![0x00, 0x00, 0x00, 0x00].into(),
        })
        .unwrap();
        hu.send(&AccessoryHIDReport {
            hid_component_identifier: 0,
            hid_report: vec![0x04, 0x00, 0x00, 0x00].into(),
        })
        .unwrap();
        let next_key = tokio::time::timeout(Duration::from_secs(1), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(next_key.contains("\"key\":\"next\""), "{next_key}");

        // Live NowPlaying push from app updates Civic over iAP2 while honoring both CsmFlag masks.
        let payload = "{\"type\":\"now_playing\",\"pid\":99,\"title\":\"晴天\",\"artist\":\"Jay\",\"album\":\"Ye Hui Mei\",\"app_name\":\"Music\",\"app_bundle_id\":\"com.apple.Music\",\"duration_ms\":269000,\"elapsed_ms\":1500,\"playback_status\":\"playing\",\"playback_speed\":100,\"alsa_active\":true}\n";
        wr.write_all(payload.as_bytes()).await.unwrap();
        wr.flush().await.unwrap();
        let np_pkt = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .0;
        let np = np_pkt.cast::<NowPlayingUpdate>().unwrap();
        let media = np.media_item_attributes.as_ref().unwrap();
        let playback = np.playback_attributes.as_ref().unwrap();
        assert_eq!(media.media_item_title.as_deref(), Some("晴天"));
        assert_eq!(media.media_item_artist, None);
        assert_eq!(playback.playback_status, Some(PlaybackStatus::Playing));
        assert_eq!(playback.playback_speed, None);

        // While alsa_active == true, HID Play (0xB0) still refreshes NowPlaying AND passes through directly.
        hu.send(&AccessoryHIDReport {
            hid_component_identifier: 0,
            hid_report: vec![0x01, 0x00, 0x00, 0x00].into(),
        })
        .unwrap();
        let refreshed2 = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .0;
        assert_eq!(
            refreshed2
                .cast::<NowPlayingUpdate>()
                .unwrap()
                .playback_attributes
                .as_ref()
                .unwrap()
                .playback_status,
            Some(PlaybackStatus::Playing)
        );
        let play_key2 = tokio::time::timeout(Duration::from_secs(1), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(play_key2.contains("\"key\":\"play\""), "{play_key2}");

        // StopNowPlayingUpdates only unsubscribes metadata; it must not force-pause playback.
        hu.send(&StopNowPlayingUpdates::default()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(120), lines.next_line())
                .await
                .is_err(),
            "StopNowPlayingUpdates must not emit synthetic Pause"
        );

        // Re-subscribing before disconnecting lets us verify the disconnect reset below.
        hu.send(&StartNowPlayingUpdates {
            media_item_attributes: Some(StartNowPlayingUpdatesMediaItemAttributes {
                media_item_title: CsmFlag::Yes,
                media_item_artist: CsmFlag::No,
                ..Default::default()
            }),
            playback_attributes: Some(StartNowPlayingUpdatesPlaybackAttributes {
                playback_status: CsmFlag::Yes,
                playback_speed: CsmFlag::No,
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();

        // Disconnecting the app socket resets latest_now_playing and notifies the subscribed HU.
        drop(wr);
        drop(lines);
        let reset_pkt = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .0;
        let reset = reset_pkt.cast::<NowPlayingUpdate>().unwrap();
        assert_eq!(
            reset.media_item_attributes.as_ref().unwrap().media_item_title.as_deref(),
            Some("")
        );
        assert_eq!(
            reset.playback_attributes.as_ref().unwrap().playback_status,
            Some(PlaybackStatus::Stopped)
        );
    };

    tokio::select! {
        _ = run_peer(true, ProbeIap2Session::new_with_bridge_addr(true, addr.clone()), phone) => panic!("probe exited"),
        _ = run_peer(false, head_unit, accessory) => panic!("head unit exited"),
        _ = check => (),
        _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("bridge test timed out"),
    }
}

#[cfg(feature = "output-carlife")]
#[tokio::test]
async fn native_bridge_transfers_resends_and_clears_now_playing_artwork() {
    use catplay_csm::files::FileTransferSetupMetaType;
    use catplay_iap2_client::CsmFileTransferEvent;
    use tokio::io::AsyncWriteExt;

    struct ArtworkHu {
        packets: mpsc::UnboundedSender<(CsmPacketBox, CsmClientHandleRef)>,
        files: mpsc::UnboundedSender<(u8, CsmFileTransferEvent)>,
    }

    #[async_trait]
    impl CsmSession for ArtworkHu {
        fn supports_file_transfer(&self) -> bool {
            true
        }
        async fn start(&mut self, _handle: CsmClientHandleRef) -> CsmSessionResult<()> {
            Ok(())
        }
        async fn on_file_event(&mut self, id: u8, ev: CsmFileTransferEvent, _handle: CsmClientHandleRef) -> CsmSessionResult<()> {
            let _ = self.files.send((id, ev));
            Ok(())
        }
        async fn respond(&mut self, packet: CsmPacketBox, handle: CsmClientHandleRef) -> CsmSessionResult<()> {
            let _ = self.packets.send((packet, handle));
            Ok(())
        }
    }

    let addr = format!("\0p2l.carlife.probe.art.{}", std::process::id());
    let art_path = std::env::temp_dir().join(format!("p2l-test-art-{}.jpg", std::process::id()));
    let art_bytes = vec![0xFFu8, 0xD8, 0xFF, 0xE0, 0x01, 0x02, 0x03, 0x04, 0xFF, 0xD9];
    std::fs::write(&art_path, &art_bytes).unwrap();

    let (phone, accessory) = tokio::io::duplex(4096);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (ftx, mut frx) = tokio::sync::mpsc::unbounded_channel();
    let head_unit = ArtworkHu { packets: tx, files: ftx };

    let check = async {
        let (request, hu) = rx.recv().await.unwrap();
        assert!(request.cast::<RequestAuthenticationCertificate>().is_some());
        hu.send(&AuthenticationCertificate {
            authentication_certificate: vec![0; 608].into(),
        })
        .unwrap();
        let _ = rx.recv().await.unwrap();
        hu.send(&AuthenticationResponse {
            authentication_response: vec![0; 64].into(),
        })
        .unwrap();
        let _ = rx.recv().await.unwrap(); // AuthenticationSucceeded
        let _ = rx.recv().await.unwrap(); // StartIdentification
        hu.send(&IdentificationInformation {
            name: "Honda Test".into(),
            current_language: "zh".into(),
            supported_language: vec!["zh".into()],
            usb_host_transport_component: Some(USBHostTransportComponent {
                transport_component_identifier: 0,
                transport_component_name: "mnIAP2".into(),
                ..Default::default()
            }),
            messages_received_from_device: vec![DeviceInformationUpdate::PACKET_ID, NowPlayingUpdate::PACKET_ID].into(),
            supported_external_accessory_protocol: vec![SupportedExternalAccessoryProtocol {
                external_accessory_protocol_identifier: 1,
                native_transport_component_identifier: Some(0),
                external_accessory_protocol_name: CARLIFE_EA_PROTOCOL.into(),
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap();
        let _ = rx.recv().await.unwrap(); // IdentificationAccepted
        let _ = rx.recv().await.unwrap(); // DeviceInformationUpdate

        let stream = tokio::net::UnixStream::connect(&addr).await.unwrap();
        let (_rd, mut wr) = stream.into_split();

        let sub = StartNowPlayingUpdates {
            media_item_attributes: Some(StartNowPlayingUpdatesMediaItemAttributes {
                media_item_title: CsmFlag::Yes,
                media_item_artwork_file_transfer_identifier: CsmFlag::Yes,
                ..Default::default()
            }),
            playback_attributes: Some(StartNowPlayingUpdatesPlaybackAttributes {
                playback_status: CsmFlag::Yes,
                ..Default::default()
            }),
            ..Default::default()
        };
        hu.send(&sub).unwrap();
        let init = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .0;
        assert_eq!(
            init.cast::<NowPlayingUpdate>()
                .unwrap()
                .media_item_attributes
                .as_ref()
                .unwrap()
                .media_item_artwork_file_transfer_identifier,
            None
        );

        let art_msg = format!(
            "{{\"type\":\"artwork\",\"seq\":1,\"path\":\"{}\"}}\n",
            art_path.display()
        );
        wr.write_all(art_msg.as_bytes()).await.unwrap();
        wr.flush().await.unwrap();

        let np1 = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .0;
        let id1 = np1
            .cast::<NowPlayingUpdate>()
            .unwrap()
            .media_item_attributes
            .as_ref()
            .unwrap()
            .media_item_artwork_file_transfer_identifier
            .expect("artwork transfer id");

        let expected_type: u16 = FileTransferSetupMetaType::NowPlayingArtworkData.into();
        let mut received1 = None;
        for _ in 0..4 {
            let (fid, ev) = tokio::time::timeout(Duration::from_secs(1), frx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(fid, id1);
            if let CsmFileTransferEvent::Completed { data, file_type, .. } = ev {
                assert_eq!(file_type, expected_type);
                received1 = Some(data);
                break;
            }
        }
        assert_eq!(received1.as_deref(), Some(art_bytes.as_slice()));

        // Re-subscribing after StopNowPlayingUpdates re-sends current artwork.
        hu.send(&StopNowPlayingUpdates::default()).unwrap();
        hu.send(&sub).unwrap();
        let np2 = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .0;
        let id2 = np2
            .cast::<NowPlayingUpdate>()
            .unwrap()
            .media_item_attributes
            .as_ref()
            .unwrap()
            .media_item_artwork_file_transfer_identifier
            .expect("re-sent artwork transfer id");
        let mut received2 = None;
        for _ in 0..4 {
            let (fid, ev) = tokio::time::timeout(Duration::from_secs(1), frx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(fid, id2);
            if let CsmFileTransferEvent::Completed { data, file_type, .. } = ev {
                assert_eq!(file_type, expected_type);
                received2 = Some(data);
                break;
            }
        }
        assert_eq!(received2.as_deref(), Some(art_bytes.as_slice()));

        // Clearing artwork sends an empty NowPlayingArtworkData transfer.
        wr.write_all(b"{\"type\":\"artwork\",\"seq\":2,\"path\":null}\n")
            .await
            .unwrap();
        wr.flush().await.unwrap();
        let np3 = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .0;
        let id3 = np3
            .cast::<NowPlayingUpdate>()
            .unwrap()
            .media_item_attributes
            .as_ref()
            .unwrap()
            .media_item_artwork_file_transfer_identifier
            .expect("clear artwork transfer id");
        let mut received3 = None;
        for _ in 0..4 {
            let (fid, ev) = tokio::time::timeout(Duration::from_secs(1), frx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(fid, id3);
            if let CsmFileTransferEvent::Completed { data, file_type, .. } = ev {
                assert_eq!(file_type, expected_type);
                received3 = Some(data);
                break;
            }
        }
        assert_eq!(received3.as_deref(), Some([].as_slice()));
    };

    tokio::select! {
        _ = run_peer(true, ProbeIap2Session::new_with_bridge_addr(true, addr.clone()), phone) => panic!("probe exited"),
        _ = run_peer(false, head_unit, accessory) => panic!("head unit exited"),
        _ = check => (),
        _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("artwork test timed out"),
    }
    let _ = std::fs::remove_file(&art_path);
}

#[cfg(feature = "output-carlife")]
#[test]
fn lyric_marquee_scrolls_long_cjk_lines_and_respects_toggle_and_width() {
    let mut marquee = LyricMarquee::default();
    assert!(marquee.set_options(true, 4)); // clamps to 8
    marquee.set_title(Some("短歌名"));
    assert!(!marquee.needs_scroll());
    assert_eq!(marquee.current_title().as_deref(), Some("短歌名"));
    assert_eq!(marquee.advance(), None);

    marquee.set_title(Some("一二三四五六七八九十"));
    assert!(marquee.needs_scroll());
    assert_eq!(marquee.current_title().as_deref(), Some("一二三四五六七八"));
    // Initial pause = 3 ticks before sliding.
    assert_eq!(marquee.advance(), None);
    assert_eq!(marquee.advance(), None);
    assert_eq!(marquee.advance(), None);
    assert_eq!(marquee.advance().as_deref(), Some("二三四五六七八九"));
    assert_eq!(marquee.advance().as_deref(), Some("三四五六七八九十"));
    // End pause = 3 ticks before wrapping back to offset 0.
    assert_eq!(marquee.advance(), None);
    assert_eq!(marquee.advance(), None);
    assert_eq!(marquee.advance(), None);
    assert_eq!(marquee.advance().as_deref(), Some("一二三四五六七八"));

    // Disabling marquee immediately restores the full uncut line.
    assert!(marquee.set_options(false, 8));
    assert!(!marquee.needs_scroll());
    assert_eq!(marquee.current_title().as_deref(), Some("一二三四五六七八九十"));
}

#[cfg(feature = "output-carlife")]
#[test]
fn startup_play_is_one_shot_and_never_replays_stale_media_controls() {
    use NativeMediaKey::*;
    let now = Instant::now();
    let later = now + Duration::from_secs(10);
    let mut pending = StartupPlay::default();
    assert_eq!(pending.key(Play, now), None);
    assert_eq!(pending.key(Play, now), None);
    assert_eq!(pending.session(true, false, later), Some(Play));
    assert_eq!(pending.session(true, false, later), None);
    assert_eq!(pending.key(Play, later), Some(Play));
    for key in [Pause, PlayPause, Next, Prev] {
        let mut startup = StartupPlay::default();
        if matches!(key, Pause | PlayPause) {
            assert_eq!(startup.key(Play, now), None);
        }
        assert_eq!(startup.key(key, now), Some(key));
        assert_eq!(startup.session(true, false, later), None);
    }
    for (ready, playing, seconds) in [(true, true, 1), (false, false, 1), (true, false, 30)] {
        let mut startup = StartupPlay::default();
        assert_eq!(startup.key(Play, now), None);
        let at = now + Duration::from_secs(seconds);
        assert_eq!(startup.session(ready, playing, at), None);
        assert_eq!(startup.session(true, false, at), None);
    }
}
