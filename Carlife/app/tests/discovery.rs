use super::bind;
use socket2::SockRef;

#[tokio::test]
async fn discovery_binds_the_device_before_opening_the_port() {
    let socket = bind("lo").unwrap();
    assert_eq!(SockRef::from(&socket).device().unwrap().as_deref(), Some(b"lo".as_slice()));
    assert_eq!(socket.local_addr().unwrap().port(), 7999);

    // The port is occupied. Device selection must fail before bind can report EADDRINUSE.
    let error = bind("p2l-no-such-ap").unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ENODEV), "{error:?}");
}
