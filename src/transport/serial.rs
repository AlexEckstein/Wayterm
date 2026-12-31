use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serialport::{DataBits, FlowControl, Parity, SerialPort, StopBits, TTYPort};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::store::model::{
    DEFAULT_SERIAL_BAUD, SERIAL_DATA_BITS_DEFAULT, SERIAL_FLOW_CONTROL_DEFAULT,
    SERIAL_PARITY_DEFAULT, SERIAL_STOP_BITS_DEFAULT, SessionConfig,
};
use crate::transport::types::{
    SharedState, Transport, TransportError, TransportEvent, TransportState, TransportType,
};

/// How long one blocking read waits before the reader re-checks its cancel
/// token. A timeout with no bytes is normal: serial TTYs never EOF.
const READ_TIMEOUT: Duration = Duration::from_millis(100);
/// How long a write may go without the port taking a byte, as when flow
/// control holds it off. A slow line that keeps taking bytes is not cut off.
const WRITE_STALL_LIMIT: Duration = Duration::from_secs(5);
/// How long a write the port cannot take waits before it tries again.
const WRITE_RETRY: Duration = Duration::from_millis(10);
/// How long a release of the port waits for the reader to notice its cancel
/// token.
const READER_JOIN_TIMEOUT: Duration = Duration::from_secs(1);

/// The port settings of one session, mapped from the stored values (doc 09
/// §Wire formats).
#[derive(Clone, Debug, PartialEq)]
struct PortSettings {
    device: String,
    baud_rate: u32,
    data_bits: DataBits,
    parity: Parity,
    stop_bits: StopBits,
    flow_control: FlowControl,
}

impl PortSettings {
    /// Map a session row. Unknown or unsupported values are errors, never
    /// silently defaulted: a wrong frame format garbles the console.
    fn from_config(config: &SessionConfig) -> Result<Self, TransportError> {
        let device = config
            .serial_device
            .as_deref()
            .filter(|d| !d.is_empty())
            .ok_or_else(|| {
                TransportError::ConnectionFailed("no serial device configured".into())
            })?;
        Ok(Self {
            device: device.to_string(),
            baud_rate: config.serial_baud_rate.unwrap_or(DEFAULT_SERIAL_BAUD),
            data_bits: map_data_bits(config.serial_data_bits.unwrap_or(SERIAL_DATA_BITS_DEFAULT))?,
            parity: map_parity(
                config
                    .serial_parity
                    .as_deref()
                    .unwrap_or(SERIAL_PARITY_DEFAULT),
            )?,
            stop_bits: map_stop_bits(config.serial_stop_bits.unwrap_or(SERIAL_STOP_BITS_DEFAULT))?,
            flow_control: map_flow_control(
                config
                    .serial_flow_control
                    .as_deref()
                    .unwrap_or(SERIAL_FLOW_CONTROL_DEFAULT),
            )?,
        })
    }
}

fn unsupported(field: &str, value: impl std::fmt::Display) -> TransportError {
    TransportError::ConnectionFailed(format!("unsupported {field} '{value}'"))
}

/// `mark` and `space` are stored values, but `serialport` 4.10 has no
/// such parity: they fail rather than open the port with the wrong frame.
fn map_parity(value: &str) -> Result<Parity, TransportError> {
    match value {
        "none" => Ok(Parity::None),
        "odd" => Ok(Parity::Odd),
        "even" => Ok(Parity::Even),
        "mark" | "space" => Err(TransportError::ConnectionFailed(format!(
            "serial parity '{value}' is not supported by this build"
        ))),
        other => Err(unsupported("serial parity", other)),
    }
}

fn map_flow_control(value: &str) -> Result<FlowControl, TransportError> {
    match value {
        "none" => Ok(FlowControl::None),
        "hardware" => Ok(FlowControl::Hardware),
        "software" => Ok(FlowControl::Software),
        other => Err(unsupported("serial flow control", other)),
    }
}

fn map_data_bits(value: u8) -> Result<DataBits, TransportError> {
    match value {
        5 => Ok(DataBits::Five),
        6 => Ok(DataBits::Six),
        7 => Ok(DataBits::Seven),
        8 => Ok(DataBits::Eight),
        other => Err(unsupported("serial data bits", other)),
    }
}

fn map_stop_bits(value: u8) -> Result<StopBits, TransportError> {
    match value {
        1 => Ok(StopBits::One),
        2 => Ok(StopBits::Two),
        other => Err(unsupported("serial stop bits", other)),
    }
}

/// Serial console transport over the `serialport` crate (doc 06
/// §Serial). Reads block, so the reader runs on tokio's blocking
/// pool; `resize` is a no-op because a serial line has no window size.
pub struct SerialTransport {
    /// The row's port settings, or why it has none: mapped once, reported
    /// by every `connect`.
    settings: Result<PortSettings, String>,
    /// `device@baud`, as the row stores them.
    description: String,
    /// The write side; the reader task owns a cloned handle.
    port: Option<Arc<Mutex<TTYPort>>>,
    reader_task: Option<JoinHandle<()>>,
    event_tx: mpsc::Sender<TransportEvent>,
    cancel_token: CancellationToken,
    /// Shared with the reader, which ends the connection when the device
    /// goes away.
    state: SharedState,
}

impl SerialTransport {
    pub fn new(config: &SessionConfig, event_tx: mpsc::Sender<TransportEvent>) -> Self {
        let settings = PortSettings::from_config(config).map_err(|err| match err {
            TransportError::ConnectionFailed(reason) => reason,
            other => other.to_string(),
        });
        let description = format!(
            "{}@{}",
            config.serial_device.as_deref().unwrap_or(""),
            config.serial_baud_rate.unwrap_or(DEFAULT_SERIAL_BAUD)
        );
        Self {
            settings,
            description,
            port: None,
            reader_task: None,
            state: SharedState::new(event_tx.clone()),
            event_tx,
            cancel_token: CancellationToken::new(),
        }
    }

    fn fail(&self, err: TransportError) -> TransportError {
        self.state.set(TransportState::Error(err.to_string()));
        err
    }

    /// Stop the reader and a write still under way, and let go of the port,
    /// which holds the device locked.
    async fn release(&mut self) {
        self.cancel_token.cancel();
        // Blocking tasks cannot be aborted; the reader exits within one
        // READ_TIMEOUT, and joining it closes its port handle.
        if let Some(task) = self.reader_task.take() {
            let _ = tokio::time::timeout(READER_JOIN_TIMEOUT, task).await;
        }
        self.port = None;
    }

    fn open(settings: &PortSettings) -> Result<TTYPort, TransportError> {
        let failed =
            |e: String| TransportError::ConnectionFailed(format!("{}: {e}", settings.device));
        let port = serialport::new(settings.device.as_str(), settings.baud_rate)
            .data_bits(settings.data_bits)
            .parity(settings.parity)
            .stop_bits(settings.stop_bits)
            .flow_control(settings.flow_control)
            .timeout(READ_TIMEOUT)
            .open_native()
            .map_err(|e| failed(e.to_string()))?;
        set_nonblocking(port.as_raw_fd()).map_err(|e| failed(e.to_string()))?;
        Ok(port)
    }
}

/// `serialport` leaves the port blocking, where a write held off by flow
/// control waits in the kernel past any limit. The reader's clone shares the
/// flag.
fn set_nonblocking(port: RawFd) -> io::Result<()> {
    // SAFETY: plain fcntl flag updates on a valid fd.
    let flagged = unsafe {
        let flags = libc::fcntl(port, libc::F_GETFL);
        flags >= 0 && libc::fcntl(port, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
    };
    if flagged {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The blocking read loop: every chunk becomes `DataReceived`; a read error
/// (device unplugged, permission revoked) is `ConnectionLost`, and the
/// transport is no longer connected — a later `connect` must not be
/// refused as "already connected".
fn read_loop(
    mut port: Box<dyn SerialPort>,
    state: SharedState,
    event_tx: mpsc::Sender<TransportEvent>,
    cancel: CancellationToken,
) {
    let mut buf = [0u8; 4096];
    while !cancel.is_cancelled() {
        match port.read(&mut buf) {
            Ok(0) => {}
            Ok(n) => {
                let event = TransportEvent::DataReceived(buf[..n].to_vec());
                if !deliver(&event_tx, event, &cancel) {
                    return; // closed
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => {
                if !cancel.is_cancelled() {
                    // Recorded before it is reported, so `state()` agrees
                    // with the event.
                    state.set(TransportState::Disconnected);
                    deliver(&event_tx, TransportEvent::ConnectionLost, &cancel);
                }
                return;
            }
        }
    }
}

/// Hand `event` over from the reader's blocking thread, waiting for room
/// until `cancel` fires: a full channel nobody drains must not keep the
/// thread, and its handle on the port, past a close. `false` when the
/// transport or the tab is closed.
fn deliver(
    event_tx: &mpsc::Sender<TransportEvent>,
    event: TransportEvent,
    cancel: &CancellationToken,
) -> bool {
    tokio::runtime::Handle::current().block_on(async {
        tokio::select! {
            biased;
            () = cancel.cancelled() => false,
            sent = event_tx.send(event) => sent.is_ok(),
        }
    })
}

/// Queue what the non-blocking `port` has room for. Not `TTYPort::write`,
/// which first waits for `POLLOUT`: the kernel raises it only once under 256
/// bytes are still queued, so a slow line would look held off.
fn write_some(port: RawFd, data: &[u8]) -> io::Result<usize> {
    // SAFETY: writing from a slice we borrow, of its length.
    let n = unsafe { libc::write(port, data.as_ptr().cast(), data.len()) };
    usize::try_from(n).map_err(|_| io::Error::last_os_error())
}

/// Write all of `data`, looping over partial writes, until the port has taken
/// nothing for [`WRITE_STALL_LIMIT`] or `cancel` fires.
fn write_all(port: RawFd, mut data: &[u8], cancel: &CancellationToken) -> io::Result<()> {
    let mut deadline = Instant::now() + WRITE_STALL_LIMIT;
    while !data.is_empty() {
        if cancel.is_cancelled() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        match write_some(port, data) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                data = &data[n..];
                deadline = Instant::now() + WRITE_STALL_LIMIT;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() != io::ErrorKind::WouldBlock => return Err(e),
            Err(_) if Instant::now() >= deadline => return Err(io::ErrorKind::TimedOut.into()),
            Err(_) => std::thread::sleep(WRITE_RETRY),
        }
    }
    Ok(())
}

#[async_trait]
impl Transport for SerialTransport {
    async fn connect(&mut self) -> Result<(), TransportError> {
        if self.state() == TransportState::Connected {
            return Err(TransportError::ChannelError("already connected".into()));
        }
        // A connection that was lost still holds the device.
        self.release().await;
        self.state.set(TransportState::Connecting);

        let settings = match &self.settings {
            Ok(settings) => settings.clone(),
            Err(reason) => {
                let err = TransportError::ConnectionFailed(reason.clone());
                return Err(self.fail(err));
            }
        };
        // Opening configures termios and takes a flock: blocking syscalls.
        let opened = tokio::task::spawn_blocking(move || {
            let port = SerialTransport::open(&settings)?;
            let reader = port
                .try_clone()
                .map_err(|e| TransportError::ConnectionFailed(e.to_string()))?;
            Ok((port, reader))
        })
        .await
        .map_err(|e| TransportError::ConnectionFailed(e.to_string()))
        .and_then(|r| r);
        let (port, reader) = match opened {
            Ok(pair) => pair,
            Err(e) => return Err(self.fail(e)),
        };

        // A fresh token per connect: a reconnect must not inherit a cancel.
        self.cancel_token = CancellationToken::new();
        self.port = Some(Arc::new(Mutex::new(port)));
        // Connected before the reader starts, so an end it reports at once
        // is never overwritten.
        self.state.set(TransportState::Connected);
        let (state, event_tx, cancel) = (
            self.state.clone(),
            self.event_tx.clone(),
            self.cancel_token.clone(),
        );
        self.reader_task = Some(tokio::task::spawn_blocking(move || {
            read_loop(reader, state, event_tx, cancel)
        }));
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), TransportError> {
        self.release().await;
        self.state.set(TransportState::Disconnected);
        Ok(())
    }

    fn state(&self) -> TransportState {
        self.state.get()
    }

    async fn write(&mut self, data: &[u8]) -> Result<(), TransportError> {
        let port = self.port.clone().ok_or(TransportError::Disconnected)?;
        let data = data.to_vec();
        let cancel = self.cancel_token.clone();
        tokio::task::spawn_blocking(move || {
            let port = port.lock().unwrap_or_else(|e| e.into_inner());
            write_all(port.as_raw_fd(), &data, &cancel)
        })
        .await
        .map_err(|e| TransportError::ChannelError(e.to_string()))?
        .map_err(TransportError::IoError)
    }

    async fn resize(&mut self, _rows: u32, _cols: u32) -> Result<(), TransportError> {
        Ok(())
    }

    /// Accepted and ignored: a serial console is a device, not a shell host
    /// session, so there is no remote tmux to persist through.
    fn set_tmux_enabled(&mut self, _enabled: bool, _session_name: String) {}

    fn transport_type(&self) -> TransportType {
        TransportType::Serial
    }

    fn description(&self) -> String {
        self.description.clone()
    }
}

/// A transport dropped without `disconnect` (the tab's close timed out)
/// still lets go of the port: the reader and a write still under way stop.
impl Drop for SerialTransport {
    fn drop(&mut self) {
        self.cancel_token.cancel();
    }
}

#[cfg(test)]
mod tests;
