//! RDP sessions via an xfreerdp subprocess (doc 08 §RDP).
//!
//! RDP is deliberately not a `Transport` (doc 03 §Transport factory): the
//! engine here owns a child process and an event stream instead of a byte
//! stream, mirroring how `vnc` stays display-free (doc 08 §VNC). The GTK
//! embedding (reparenting xfreerdp into a container widget) lives in
//! `ui::tabs::rdp`; everything here is tokio-side and `Send`.
//!
//! - [`cert`]: certificate pins and fingerprints, for the TOFU trust kept in
//!   the `rdp_trust` store table.
//! - [`process`]: argv builder, binary probe, and the child wrapper.

pub mod cert;
pub mod process;

pub use cert::{CERT_ARG_PREFIX, changed_fingerprint, is_valid_fingerprint};
pub use process::{
    BINARY_NAMES, CONNECT_ERROR_MARKER, CONNECTED_DELAY, ErrorRing, MIN_FREERDP_MAJOR,
    RING_CAPACITY, RdpProcess, RdpProcessEvent, RdpSpec, TERMINATE_GRACE, build_args, exit_event,
    find_binary_in, is_supported_version, minimal_env, parse_version, probe_binary,
};
