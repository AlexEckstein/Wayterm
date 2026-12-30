//! `SerialTransport` against a real TTY with no hardware: the slave side of
//! a PTY pair is a genuine tty device that `serialport` opens by path, and
//! the master side plays the far end of the cable.
//!
//! With `SERIAL_TEST_DEVICE` and `SERIAL_TEST_BAUD` set, the same checks
//! also run against real hardware (see `scripts/serial-loopback.sh`): with
//! `SERIAL_TEST_PEER` naming the second port of a two-port null-modem
//! loopback, that port is the far end; without it, the device needs a
//! TX→RX jumper and its own output must echo back. Unset, the hardware
//! test skips — a missing device never fails `cargo test`.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio::time::timeout;

use wayterm::store::model::{SessionConfig, SessionType};
use wayterm::transport::serial::SerialTransport;
use wayterm::transport::types::{Transport, TransportError, TransportEvent, TransportState};

const DEADLINE: Duration = Duration::from_secs(5);

/// A PTY pair: the master as a non-blocking `File`, the slave's path. The
/// slave fd stays open so the master never sees a hang-up.
struct Pty {
    master: File,
    _slave: OwnedFd,
    slave_path: String,
}

fn openpty() -> Pty {
    let (mut master, mut slave) = (0, 0);
    let mut name = [0 as libc::c_char; 128];
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            name.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(rc, 0, "openpty: {}", io::Error::last_os_error());
    unsafe {
        let flags = libc::fcntl(master, libc::F_GETFL);
        libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    let slave_path = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    Pty {
        master: unsafe { File::from_raw_fd(master) },
        _slave: unsafe { OwnedFd::from_raw_fd(slave) },
        slave_path,
    }
}

fn serial_config(device: &str, baud: u32) -> SessionConfig {
    SessionConfig {
        session_type: SessionType::Serial,
        serial_device: Some(device.into()),
        serial_baud_rate: Some(baud),
        ..SessionConfig::default()
    }
}

/// Collect `DataReceived` until `expected` has arrived.
async fn expect_output(rx: &mut mpsc::Receiver<TransportEvent>, expected: &[u8]) {
    let mut seen = Vec::new();
    let collect = async {
        while !seen.windows(expected.len()).any(|w| w == expected) {
            match rx.recv().await {
                Some(TransportEvent::DataReceived(data)) => seen.extend(data),
                Some(TransportEvent::ConnectionLost) | None => panic!("connection lost"),
                Some(_) => {}
            }
        }
    };
    timeout(DEADLINE, collect)
        .await
        .unwrap_or_else(|_| panic!("no {expected:?} in output (saw {seen:?})"));
}

/// Read from the far end until `expected` arrives; `WouldBlock` (PTY
/// master) and `TimedOut` (serialport peer) both mean "nothing yet".
fn expect_far_end(far: &mut dyn Read, expected: &[u8]) {
    let deadline = Instant::now() + DEADLINE;
    let mut seen = Vec::new();
    let mut buf = [0u8; 256];
    while !seen.windows(expected.len()).any(|w| w == expected) {
        assert!(
            Instant::now() < deadline,
            "far end never saw {expected:?} (saw {seen:?})"
        );
        match far.read(&mut buf) {
            Ok(n) => seen.extend_from_slice(&buf[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("far end read: {e}"),
        }
    }
}

/// Output shows, input is taken, resize is a no-op, disconnect is clean.
/// `far` is the other end of the line; `None` means a TX→RX loopback.
async fn exercise(device: &str, baud: u32, far: Option<&mut (dyn ReadWrite + Send)>) {
    let (tx, mut rx) = mpsc::channel(64);
    let mut transport = SerialTransport::new(&serial_config(device, baud), tx);
    transport.connect().await.expect("connect");
    assert_eq!(transport.state(), TransportState::Connected);
    assert_eq!(transport.description(), format!("{device}@{baud}"));
    transport.resize(40, 120).await.expect("resize is a no-op");

    match far {
        Some(far) => {
            far.write_all(b"console says hi\r\n").unwrap();
            expect_output(&mut rx, b"console says hi").await;
            transport.write(b"typed input\r").await.expect("write");
            expect_far_end(far, b"typed input\r");
        }
        None => {
            transport.write(b"loopback probe").await.expect("write");
            expect_output(&mut rx, b"loopback probe").await;
        }
    }

    transport.disconnect().await.expect("disconnect");
    transport.disconnect().await.expect("disconnect twice");
    assert_eq!(transport.state(), TransportState::Disconnected);
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

#[tokio::test]
async fn pty_console_shows_output_and_takes_input() {
    let mut pty = openpty();
    let path = pty.slave_path.clone();
    exercise(&path, 115_200, Some(&mut pty.master)).await;
}

#[tokio::test]
async fn pty_reconnects_after_disconnect() {
    let mut pty = openpty();
    let path = pty.slave_path.clone();
    exercise(&path, 9_600, Some(&mut pty.master)).await;
    exercise(&path, 9_600, Some(&mut pty.master)).await;
}

#[tokio::test]
async fn hardware_device_shows_output_and_takes_input() {
    let (Ok(device), Ok(baud)) = (
        std::env::var("SERIAL_TEST_DEVICE"),
        std::env::var("SERIAL_TEST_BAUD"),
    ) else {
        println!("SERIAL_TEST_DEVICE/SERIAL_TEST_BAUD unset; skipping hardware serial test");
        return;
    };
    let baud: u32 = baud.parse().expect("SERIAL_TEST_BAUD must be a number");
    match std::env::var("SERIAL_TEST_PEER") {
        Ok(peer) => {
            let mut peer = serialport::new(peer, baud)
                .timeout(Duration::from_millis(100))
                .open()
                .expect("open SERIAL_TEST_PEER");
            exercise(&device, baud, Some(&mut peer)).await;
        }
        Err(_) => exercise(&device, baud, None).await,
    }
}

#[tokio::test]
async fn hang_up_is_connection_lost() {
    let pty = openpty();
    let (tx, mut rx) = mpsc::channel(64);
    let mut transport = SerialTransport::new(&serial_config(&pty.slave_path, 115_200), tx);
    transport.connect().await.expect("connect");
    drop(pty.master); // the far end goes away, like an unplugged adapter
    let lost = async {
        loop {
            match rx.recv().await {
                Some(TransportEvent::ConnectionLost) => break,
                Some(_) => {}
                None => panic!("event channel closed"),
            }
        }
    };
    timeout(DEADLINE, lost).await.expect("ConnectionLost");
    // The transport agrees it is no longer connected, so a reconnect is
    // attempted (and fails on the vanished device) instead of being refused
    // as "already connected".
    assert_eq!(transport.state(), TransportState::Disconnected);
    let retry = transport.connect().await;
    assert!(
        matches!(retry, Err(TransportError::ConnectionFailed(_))),
        "{retry:?}"
    );
    transport.disconnect().await.expect("disconnect");
}

/// A far end that reads nothing holds a write off, as flow control that is
/// never released does: the write fails instead of blocking for ever, and
/// the port can be closed and opened again.
#[tokio::test]
async fn a_write_held_off_fails_and_leaves_the_port_usable() {
    let pty = openpty();
    let (tx, _rx) = mpsc::channel(64);
    let mut transport = SerialTransport::new(&serial_config(&pty.slave_path, 115_200), tx);
    transport.connect().await.expect("connect");

    let started = Instant::now();
    let data = vec![b'x'; 1 << 20];
    let Ok(written) = timeout(3 * DEADLINE, transport.write(&data)).await else {
        drop(pty.master); // ends the stuck write, so the runtime can stop
        panic!("the write never returned");
    };
    assert!(
        matches!(written, Err(TransportError::IoError(ref e)) if e.kind() == io::ErrorKind::TimedOut),
        "{written:?}"
    );
    assert!(started.elapsed() >= DEADLINE, "{:?}", started.elapsed());

    transport.disconnect().await.expect("disconnect");
    transport.connect().await.expect("connect again");
    transport.disconnect().await.expect("disconnect");
}

/// A line that is only slow keeps taking bytes: a write that lasts longer
/// than the limit on a stall still arrives whole.
#[tokio::test]
async fn a_slow_far_end_gets_the_whole_write() {
    let pty = openpty();
    let (tx, _rx) = mpsc::channel(64);
    let mut transport = SerialTransport::new(&serial_config(&pty.slave_path, 115_200), tx);
    transport.connect().await.expect("connect");

    // At most 1 KiB every 50 ms: these 128 KiB take over 6 s.
    let data = vec![b'x'; 128 * 1024];
    let expected = data.len();
    let mut far = pty.master.try_clone().expect("clone the master");
    let reader = std::thread::spawn(move || {
        let mut received = 0;
        let mut buf = [0u8; 1024];
        let deadline = Instant::now() + 6 * DEADLINE;
        while received < expected && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
            match far.read(&mut buf) {
                Ok(n) => received += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
        }
        received
    });
    let started = Instant::now();
    transport.write(&data).await.expect("write");
    assert!(started.elapsed() > DEADLINE, "{:?}", started.elapsed());
    assert_eq!(reader.join().expect("far end"), expected);
    transport.disconnect().await.expect("disconnect");
}

/// Whether another transport can open `path` within a second.
async fn opens_within_a_second(path: &str) -> Result<(), TransportError> {
    let (tx, _rx) = mpsc::channel(64);
    let mut next = SerialTransport::new(&serial_config(path, 115_200), tx);
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match next.connect().await {
            Ok(()) => return next.disconnect().await,
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
}

/// Dropped without `disconnect`, as by a tab whose close timed out, the
/// transport still lets go of the port.
#[tokio::test]
async fn a_dropped_transport_releases_the_port() {
    let pty = openpty();
    let (tx, _rx) = mpsc::channel(64);
    let mut transport = SerialTransport::new(&serial_config(&pty.slave_path, 115_200), tx);
    transport.connect().await.expect("connect");
    drop(transport);
    opens_within_a_second(&pty.slave_path)
        .await
        .expect("the port is free");
}

/// Closing lets go of the port also while the reader waits for room to hand
/// its output over.
#[tokio::test]
async fn closing_releases_the_port_with_output_nobody_takes() {
    for disconnect in [true, false] {
        let mut pty = openpty();
        // One event's room, taken by the first state change.
        let (tx, _rx) = mpsc::channel(1);
        let mut transport = SerialTransport::new(&serial_config(&pty.slave_path, 115_200), tx);
        transport.connect().await.expect("connect");
        pty.master.write_all(b"unread").expect("far end write");
        tokio::time::sleep(Duration::from_millis(300)).await;

        if disconnect {
            transport.disconnect().await.expect("disconnect");
        }
        drop(transport);
        opens_within_a_second(&pty.slave_path)
            .await
            .unwrap_or_else(|e| panic!("still held, disconnect {disconnect}: {e}"));
    }
}

/// The same while a write is still held off.
#[tokio::test]
async fn a_transport_dropped_mid_write_releases_the_port() {
    let pty = openpty();
    let (tx, _rx) = mpsc::channel(64);
    let mut transport = SerialTransport::new(&serial_config(&pty.slave_path, 115_200), tx);
    transport.connect().await.expect("connect");
    let data = vec![b'x'; 1 << 20];
    let written = timeout(Duration::from_millis(500), transport.write(&data)).await;
    assert!(written.is_err(), "the write was not held off: {written:?}");
    drop(transport);
    opens_within_a_second(&pty.slave_path)
        .await
        .expect("the port is free");
}
