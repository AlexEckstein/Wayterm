//! The session dialog's widgets that belong to one group only: the Serial,
//! RDP, VNC and Local Shell groups, and the Terminal group.

use gtk4::prelude::*;

use super::form::FormGrid;
use super::model::{
    DialogFields, OverridePicker, backend_picker, format_resolution, scheme_picker,
};
use crate::store::model::{
    DEFAULT_SERIAL_BAUD, RDP_COLOR_DEPTH_DEFAULT, RDP_COLOR_DEPTHS, SERIAL_DATA_BITS,
    SERIAL_DATA_BITS_DEFAULT, SERIAL_FLOW_CONTROL_DEFAULT, SERIAL_FLOW_CONTROLS, SERIAL_PARITIES,
    SERIAL_PARITY_DEFAULT, SERIAL_STOP_BITS, SERIAL_STOP_BITS_DEFAULT, SessionConfig, vocab_index,
};
use crate::ui::widgets::error_label;

pub(super) const VNC_UNENCRYPTED_NOTE: &str =
    "VNC is not encrypted. Tunnel it over SSH on untrusted networks.";
const VNC_KEYRING_NOTE: &str = "The VNC password is looked up in your OS keyring \
                                (saved sessions only) — never stored in Wayterm's database. \
                                Save it with your keyring tools (or via KeePassXC's Secret \
                                Service); the connect prompt stores nothing.";

const BACKEND_TOOLTIP: &str = "The terminal this session's tabs open in; Default follows \
                               Settings. Open tabs keep theirs.";
const SCHEME_TOOLTIP: &str = "This session's colors; Default follows the backend's scheme \
                              in Settings. A text or background color set there still applies.";

fn text(value: &Option<String>) -> String {
    value.clone().unwrap_or_default()
}

/// The Serial group: the line settings.
#[derive(Clone)]
pub(super) struct SerialRows {
    pub(super) device: gtk4::Entry,
    pub(super) baud: gtk4::SpinButton,
    pub(super) data_bits: gtk4::DropDown,
    pub(super) parity: gtk4::DropDown,
    pub(super) stop_bits: gtk4::DropDown,
    pub(super) flow_control: gtk4::DropDown,
}

impl SerialRows {
    /// The group's grid and its widgets, at their defaults.
    pub(super) fn new() -> (FormGrid, Self) {
        let mut serial = FormGrid::new(6);
        let serial_device = serial.entry("Device:", "/dev/ttyUSB0");
        let serial_baud = serial.spin("Baud:", 50.0, 4_000_000.0);
        let serial_data_bits = serial.dropdown("Data Bits:", &SERIAL_DATA_BITS);
        let serial_parity = serial.dropdown("Parity:", &SERIAL_PARITIES);
        let serial_stop_bits = serial.dropdown("Stop Bits:", &SERIAL_STOP_BITS);
        let serial_flow_control = serial.dropdown("Flow Control:", &SERIAL_FLOW_CONTROLS);
        let rows = Self {
            device: serial_device,
            baud: serial_baud,
            data_bits: serial_data_bits,
            parity: serial_parity,
            stop_bits: serial_stop_bits,
            flow_control: serial_flow_control,
        };
        let defaults = DialogFields::default();
        rows.baud.set_value(defaults.serial_baud.into());
        for (dropdown, index) in [
            (&rows.data_bits, defaults.serial_data_bits_index),
            (&rows.parity, defaults.serial_parity_index),
            (&rows.stop_bits, defaults.serial_stop_bits_index),
            (&rows.flow_control, defaults.serial_flow_control_index),
        ] {
            dropdown.set_selected(index);
        }
        (serial, rows)
    }

    pub(super) fn fill(&self, config: &SessionConfig) {
        self.device.set_text(&text(&config.serial_device));
        let baud = config
            .serial_baud_rate
            .filter(|b| *b > 0)
            .unwrap_or(DEFAULT_SERIAL_BAUD);
        self.baud.set_value(baud.into());
        self.data_bits.set_selected(vocab_index(
            &SERIAL_DATA_BITS,
            config.serial_data_bits,
            SERIAL_DATA_BITS_DEFAULT,
        ));
        self.parity.set_selected(vocab_index(
            &SERIAL_PARITIES,
            config.serial_parity.as_deref(),
            SERIAL_PARITY_DEFAULT,
        ));
        self.stop_bits.set_selected(vocab_index(
            &SERIAL_STOP_BITS,
            config.serial_stop_bits,
            SERIAL_STOP_BITS_DEFAULT,
        ));
        self.flow_control.set_selected(vocab_index(
            &SERIAL_FLOW_CONTROLS,
            config.serial_flow_control.as_deref(),
            SERIAL_FLOW_CONTROL_DEFAULT,
        ));
    }
}

/// The RDP group. The message line says why OK refuses the resolution.
#[derive(Clone)]
pub(super) struct RdpRows {
    pub(super) domain: gtk4::Entry,
    pub(super) resolution: gtk4::Entry,
    pub(super) resolution_message: gtk4::Label,
    pub(super) color_depth: gtk4::DropDown,
}

impl RdpRows {
    /// The group's grid and its widgets, at their defaults.
    pub(super) fn new() -> (FormGrid, Self) {
        let mut rdp = FormGrid::new(6);
        let rdp_domain = rdp.entry("Domain:", "optional");
        let rdp_resolution = rdp.entry("Resolution:", "1024x768 (default)");
        let resolution_message = error_label();
        resolution_message.set_visible(false);
        rdp.span(&resolution_message);
        let rdp_color_depth = rdp.dropdown("Color Depth:", &RDP_COLOR_DEPTHS);
        rdp_color_depth.set_selected(DialogFields::default().rdp_color_depth_index);
        let rows = Self {
            domain: rdp_domain,
            resolution: rdp_resolution,
            resolution_message,
            color_depth: rdp_color_depth,
        };
        (rdp, rows)
    }

    pub(super) fn fill(&self, config: &SessionConfig) {
        self.domain.set_text(&text(&config.rdp_domain));
        self.resolution
            .set_text(&format_resolution(config.rdp_width, config.rdp_height));
        self.color_depth.set_selected(vocab_index(
            &RDP_COLOR_DEPTHS,
            config.rdp_color_depth,
            RDP_COLOR_DEPTH_DEFAULT,
        ));
    }
}

/// VNC has no widget of its own to read, only two notes.
pub(super) fn vnc_rows() -> FormGrid {
    let mut vnc = FormGrid::new(6);
    for note in [VNC_UNENCRYPTED_NOTE, VNC_KEYRING_NOTE] {
        vnc.span(
            &gtk4::Label::builder()
                .label(note)
                .wrap(true)
                .xalign(0.0)
                .build(),
        );
    }
    vnc
}

/// The Local Shell group.
#[derive(Clone)]
pub(super) struct LocalRows {
    pub(super) shell: gtk4::Entry,
    pub(super) working_dir: gtk4::Entry,
}

impl LocalRows {
    pub(super) fn new() -> (FormGrid, Self) {
        let mut local = FormGrid::new(6);
        let local_shell = local.entry("Shell:", "$SHELL (default)");
        let local_working_dir = local.entry("Working Directory:", "~ (default)");
        let rows = Self {
            shell: local_shell,
            working_dir: local_working_dir,
        };
        (local, rows)
    }

    pub(super) fn fill(&self, config: &SessionConfig) {
        self.shell.set_text(&text(&config.local_shell));
        self.working_dir.set_text(&text(&config.local_working_dir));
    }
}

/// Overrides of the Settings rows for this session's tabs (doc 02
/// §Backend selection, §Color schemes).
#[derive(Clone)]
pub(super) struct TerminalRows {
    pub(super) backend: gtk4::DropDown,
    pub(super) backend_picker: OverridePicker,
    pub(super) color_scheme: gtk4::DropDown,
    pub(super) scheme_picker: OverridePicker,
}

impl TerminalRows {
    /// The pickers are built around the edited row's overrides.
    pub(super) fn new(config: &SessionConfig) -> (FormGrid, Self) {
        let mut terminal = FormGrid::new(6);
        let backend_picker = backend_picker(config.preferred_backend.as_deref());
        let terminal_backend = terminal.dropdown("Backend:", &backend_picker.labels);
        terminal_backend.set_selected(backend_picker.selected);
        terminal_backend.set_tooltip_text(Some(BACKEND_TOOLTIP));
        let scheme_picker = scheme_picker(config.color_scheme.as_deref());
        let color_scheme = terminal.dropdown("Color Scheme:", &scheme_picker.labels);
        color_scheme.set_selected(scheme_picker.selected);
        color_scheme.set_tooltip_text(Some(SCHEME_TOOLTIP));
        let rows = Self {
            backend: terminal_backend,
            backend_picker,
            color_scheme,
            scheme_picker,
        };
        (terminal, rows)
    }
}
