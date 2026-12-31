//! The session dialog: create or edit a [`SessionConfig`] (doc 09).
//!
//! [`config_from_fields`] (in `model`) holds all of the mapping and is
//! display-free; the GTK part only gathers [`DialogFields`]. Choosing a
//! type reveals that type's group (SSH: auth, tmux, compression, jump
//! host, forwards; serial: line settings; RDP: domain, resolution, depth;
//! local: shell and directory; VNC: notes that it is not encrypted and that
//! its password lives in the keyring). Only the selected group's values are stored.
//! Types with a terminal also show the Terminal group: the session's
//! backend and color scheme overrides.
//!
//! For the password and key methods the SSH group also takes the password
//! or key passphrase (`secret`), kept only long enough to hand to the
//! keyring when its save box is checked — the session row never holds it
//! (doc 05). The key method has the key file too (`key_file`).
//!
//! The tmux entry shows the full remote name (`wayterm-<suffix>`), which
//! is what `tmux list-sessions` prints; the row stores the bare suffix.
//! The entry follows the Name field until the user edits it.

use std::cell::Cell;
use std::rc::Rc;

use gtk4::prelude::*;

use crate::store::model::{
    AuthMethod, DEFAULT_SERIAL_BAUD, Folder, RDP_COLOR_DEPTH_DEFAULT, RDP_COLOR_DEPTHS,
    SERIAL_DATA_BITS, SERIAL_DATA_BITS_DEFAULT, SERIAL_FLOW_CONTROL_DEFAULT, SERIAL_FLOW_CONTROLS,
    SERIAL_PARITIES, SERIAL_PARITY_DEFAULT, SERIAL_STOP_BITS, SERIAL_STOP_BITS_DEFAULT,
    SessionConfig, SessionType, vocab_index,
};
use crate::transport::keys::KeyFile;
use crate::ui::dialogs::tunnels::editor::RuleEditor;
use crate::ui::dialogs::tunnels::model::{ForwardRuleDraft, V2_NOTE, drafts_from_rules};
use crate::ui::icons::{IconPicker, session_type_icon};
use crate::ui::widgets::{Modal, button_row, dim_label, error_label, release_wheel, set_margins};

mod key_file;
mod model;
mod secret;
pub(in crate::ui) use key_file::KeyFileField;
pub use model::*;
pub use secret::{ForgetSecretFn, SecretActions, SecretSavedFn, StoreSecretFn};
use secret::{KEY_PASSPHRASE, PASSWORD, SecretChange, SecretRows, SshSecret};

// ---------------------------------------------------------------------------
// GTK layer
// ---------------------------------------------------------------------------

const VNC_UNENCRYPTED_NOTE: &str =
    "VNC is not encrypted. Tunnel it over SSH on untrusted networks.";
const VNC_KEYRING_NOTE: &str = "The VNC password is looked up in your OS keyring \
                                (saved sessions only) — never stored in Wayterm's database. \
                                Save it with your keyring tools (or via KeePassXC's Secret \
                                Service); the connect prompt stores nothing.";
const TMUX_LABEL: &str = "Persist via tmux — survive reconnects; sessions on the remote host \
                          are named wayterm-<session name>";
const COMPRESSION_LABEL: &str = "Compress traffic";
const COMPRESSION_TOOLTIP: &str = "Helps on slow links, costs CPU on fast ones. A server \
                                   without compression still connects, uncompressed. Open \
                                   tabs keep their connection.";

const BACKEND_TOOLTIP: &str = "The terminal this session's tabs open in; Default follows \
                               Settings. Open tabs keep theirs.";
const SCHEME_TOOLTIP: &str = "This session's colors; Default follows the backend's scheme \
                              in Settings. A text or background color set there still applies.";

/// Persists the saved session: its id, or why saving failed.
pub type SaveSessionFn = Box<dyn Fn(&SessionConfig) -> Result<i64, String>>;

/// Labelled rows in a two-column grid.
struct FormGrid {
    grid: gtk4::Grid,
    row: i32,
}

impl FormGrid {
    fn new(margin: i32) -> Self {
        let grid = gtk4::Grid::builder()
            .row_spacing(6)
            .column_spacing(12)
            .build();
        set_margins(&grid, margin);
        Self { grid, row: 0 }
    }

    fn add(&mut self, label: &str, widget: &impl IsA<gtk4::Widget>) {
        let label = gtk4::Label::builder()
            .label(label)
            .halign(gtk4::Align::End)
            .build();
        self.grid.attach(&label, 0, self.row, 1, 1);
        self.grid.attach(widget, 1, self.row, 1, 1);
        self.row += 1;
    }

    fn entry(&mut self, label: &str, placeholder: &str) -> gtk4::Entry {
        let entry = gtk4::Entry::builder()
            .hexpand(true)
            .placeholder_text(placeholder)
            .activates_default(true)
            .build();
        self.add(label, &entry);
        entry
    }

    /// The dialog scrolls, so the spin leaves the wheel to it.
    fn spin(&mut self, label: &str, min: f64, max: f64) -> gtk4::SpinButton {
        let spin = gtk4::SpinButton::with_range(min, max, 1.0);
        release_wheel(&spin);
        self.add(label, &spin);
        spin
    }

    fn dropdown<T: ToString>(&mut self, label: &str, values: &[T]) -> gtk4::DropDown {
        let labels: Vec<String> = values.iter().map(ToString::to_string).collect();
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        let dropdown = gtk4::DropDown::builder()
            .model(&gtk4::StringList::new(&labels))
            .hexpand(true)
            .build();
        self.add(label, &dropdown);
        dropdown
    }

    /// A widget spanning both columns.
    fn span(&mut self, widget: &impl IsA<gtk4::Widget>) {
        self.grid.attach(widget, 0, self.row, 2, 1);
        self.row += 1;
    }

    /// The rows under a title, in a revealer that starts hidden.
    fn into_group(self, title: &str) -> gtk4::Revealer {
        let content = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        let title = gtk4::Label::builder()
            .label(title)
            .halign(gtk4::Align::Start)
            .margin_start(6)
            .margin_top(8)
            .build();
        content.append(&title);
        content.append(&self.grid);
        gtk4::Revealer::builder()
            .child(&content)
            .transition_type(gtk4::RevealerTransitionType::SlideDown)
            .build()
    }
}

/// The per-type groups, by type index, and the Terminal group.
#[derive(Clone)]
struct TypeGroups {
    per_type: [gtk4::Revealer; 5],
    terminal: gtk4::Revealer,
}

impl TypeGroups {
    fn apply(&self, type_index: u32) {
        for (index, group) in self.per_type.iter().enumerate() {
            group.set_reveal_child(index as u32 == type_index);
        }
        self.terminal
            .set_reveal_child(session_type_from_index(type_index).has_terminal());
    }
}

/// The tmux entry follows the Name field until the user edits it.
#[derive(Clone, Default)]
struct TmuxNameFollow {
    overridden: Rc<Cell<bool>>,
    /// Set while we write the entry ourselves, so `changed` is not taken
    /// for a user edit.
    programmatic: Rc<Cell<bool>>,
}

impl TmuxNameFollow {
    fn fill(&self, entry: &gtk4::Entry, text: &str) {
        self.programmatic.set(true);
        entry.set_text(text);
        self.programmatic.set(false);
    }
}

#[derive(Clone)]
struct Widgets {
    name: gtk4::Entry,
    session_type: gtk4::DropDown,
    type_message: gtk4::Label,
    folder: gtk4::DropDown,
    host: gtk4::Entry,
    port: gtk4::SpinButton,
    username: gtk4::Entry,
    auth: gtk4::DropDown,
    key_file: KeyFileField,
    secrets: [SecretRows; 2],
    icon: IconPicker,
    tmux: gtk4::CheckButton,
    tmux_name: gtk4::Entry,
    compression: gtk4::CheckButton,
    jump: gtk4::DropDown,
    jump_ids: Vec<Option<i64>>,
    jump_message: gtk4::Label,
    forward_rules: RuleEditor,
    forward_error: gtk4::Label,
    serial_device: gtk4::Entry,
    serial_baud: gtk4::SpinButton,
    serial_data_bits: gtk4::DropDown,
    serial_parity: gtk4::DropDown,
    serial_stop_bits: gtk4::DropDown,
    serial_flow_control: gtk4::DropDown,
    rdp_domain: gtk4::Entry,
    rdp_resolution: gtk4::Entry,
    resolution_message: gtk4::Label,
    rdp_color_depth: gtk4::DropDown,
    local_shell: gtk4::Entry,
    local_working_dir: gtk4::Entry,
    terminal_backend: gtk4::DropDown,
    backend_picker: OverridePicker,
    color_scheme: gtk4::DropDown,
    scheme_picker: OverridePicker,
}

impl Widgets {
    /// The current values over `base`, the edited row.
    fn fields(&self, base: &SessionConfig) -> DialogFields {
        DialogFields {
            name: self.name.text().into(),
            type_index: self.session_type.selected(),
            folder_index: self.folder.selected(),
            host: self.host.text().into(),
            port: self.port.value() as u32,
            username: self.username.text().into(),
            auth_index: self.auth.selected(),
            key_path: self.key_file.path(),
            icon: self.icon.icon().unwrap_or_default(),
            tmux_enabled: self.tmux.is_active(),
            tmux_session_name: self.tmux_name.text().into(),
            ssh_compression: self.compression.is_active(),
            jump_session_id: self
                .jump_ids
                .get(self.jump.selected() as usize)
                .copied()
                .flatten(),
            forward_drafts: self.forward_rules.drafts(),
            serial_device: self.serial_device.text().into(),
            serial_baud: self.serial_baud.value() as u32,
            serial_data_bits_index: self.serial_data_bits.selected(),
            serial_parity_index: self.serial_parity.selected(),
            serial_stop_bits_index: self.serial_stop_bits.selected(),
            serial_flow_control_index: self.serial_flow_control.selected(),
            rdp_domain: self.rdp_domain.text().into(),
            rdp_resolution: self.rdp_resolution.text().into(),
            rdp_color_depth_index: self.rdp_color_depth.selected(),
            local_shell: self.local_shell.text().into(),
            local_working_dir: self.local_working_dir.text().into(),
            terminal_backend: self.backend_picker.value(self.terminal_backend.selected()),
            color_scheme: self.scheme_picker.value(self.color_scheme.selected()),
            base: base.clone(),
        }
    }

    fn apply_auth(&self) {
        show_auth_rows(&self.key_file, &self.secrets, self.auth.selected());
    }

    /// Show why OK cannot save `fields`, if saving would lose something from
    /// the selected type's group or cut off the sessions that jump through
    /// this one; `false` when it can.
    fn refuses(&self, fields: &DialogFields, peers: &[SessionConfig]) -> bool {
        // What an earlier OK said may no longer hold. The jump host's
        // message follows the dropdown.
        self.type_message.set_visible(false);
        self.forward_error.set_text("");
        self.resolution_message.set_visible(false);
        let session_type = session_type_from_index(fields.type_index);
        let refusal = type_save_error(peers, &fields.base, &session_type)
            .map(|message| (&self.type_message, message))
            .or_else(|| match session_type {
                SessionType::SSH => self
                    .forward_rules
                    .rules()
                    .err()
                    .map(|message| (&self.forward_error, message))
                    .or_else(|| {
                        jump_save_error(peers, fields.base.id, fields.jump_session_id)
                            .map(|message| (&self.jump_message, message))
                    }),
                SessionType::RDP => resolution_error(&fields.rdp_resolution)
                    .map(|message| (&self.resolution_message, message)),
                _ => None,
            });
        if let Some((label, message)) = &refusal {
            label.set_text(message);
            label.set_visible(true);
            scroll_into_view(*label);
        }
        refusal.is_some()
    }

    /// What OK does to the keyring; the auth methods exclude each other,
    /// so there is one change at most.
    fn secret_change(&self) -> Option<(&'static SshSecret, SecretChange)> {
        let (type_index, auth_index) = (self.session_type.selected(), self.auth.selected());
        self.secrets
            .iter()
            .find_map(|rows| Some((rows.secret, rows.change(type_index, auth_index)?)))
    }

    fn fill(&self, config: &SessionConfig, folders: &[Folder]) {
        let text = |value: &Option<String>| value.clone().unwrap_or_default();
        self.name.set_text(&config.name);
        self.session_type
            .set_selected(type_index_for(&config.session_type));
        let folder_index = config
            .folder_id
            .and_then(|id| folders.iter().position(|f| f.id == id))
            .map_or(0, |i| i as u32 + 1);
        self.folder.set_selected(folder_index);
        self.host.set_text(&text(&config.host));
        let port = config
            .port
            .or_else(|| config.session_type.default_port())
            .unwrap_or(PORT_SPIN_PLACEHOLDER);
        self.port.set_value(port.into());
        self.username.set_text(&text(&config.username));
        self.auth
            .set_selected(auth_index_for(config.auth_method.as_ref()));
        self.key_file.set_path(&text(&config.key_path));
        self.icon
            .set_default(session_type_icon(&config.session_type));
        self.icon.set_icon(config.icon.as_deref());
        self.tmux.set_active(config.tmux_enabled);
        self.compression
            .set_active(config.ssh_options.as_ref().is_some_and(|o| o.compression));
        self.serial_device.set_text(&text(&config.serial_device));
        let baud = config
            .serial_baud_rate
            .filter(|b| *b > 0)
            .unwrap_or(DEFAULT_SERIAL_BAUD);
        self.serial_baud.set_value(baud.into());
        self.serial_data_bits.set_selected(vocab_index(
            &SERIAL_DATA_BITS,
            config.serial_data_bits,
            SERIAL_DATA_BITS_DEFAULT,
        ));
        self.serial_parity.set_selected(vocab_index(
            &SERIAL_PARITIES,
            config.serial_parity.as_deref(),
            SERIAL_PARITY_DEFAULT,
        ));
        self.serial_stop_bits.set_selected(vocab_index(
            &SERIAL_STOP_BITS,
            config.serial_stop_bits,
            SERIAL_STOP_BITS_DEFAULT,
        ));
        self.serial_flow_control.set_selected(vocab_index(
            &SERIAL_FLOW_CONTROLS,
            config.serial_flow_control.as_deref(),
            SERIAL_FLOW_CONTROL_DEFAULT,
        ));
        self.rdp_domain.set_text(&text(&config.rdp_domain));
        self.rdp_resolution
            .set_text(&format_resolution(config.rdp_width, config.rdp_height));
        self.rdp_color_depth.set_selected(vocab_index(
            &RDP_COLOR_DEPTHS,
            config.rdp_color_depth,
            RDP_COLOR_DEPTH_DEFAULT,
        ));
        self.local_shell.set_text(&text(&config.local_shell));
        self.local_working_dir
            .set_text(&text(&config.local_working_dir));
    }
}

/// Scroll the dialog's fields so that `widget`, one of them, shows.
fn scroll_into_view(widget: &impl IsA<gtk4::Widget>) {
    let viewport = widget.ancestor(gtk4::Viewport::static_type());
    if let Some(viewport) = viewport.and_downcast::<gtk4::Viewport>() {
        viewport.scroll_to(widget, None);
    }
}

/// Show the key file and the secret as far as the chosen auth method uses
/// them.
fn show_auth_rows(key_file: &KeyFileField, secrets: &[SecretRows], auth_index: u32) {
    let key = auth_index == auth_index_for(Some(&AuthMethod::Key));
    key_file.widget().set_visible(key);
    for secret in secrets {
        secret.rows.set_visible(secret.secret.shows_for(auth_index));
    }
}

/// The dialog. Build with [`Self::new_session`] or [`Self::edit`], then
/// [`Self::run`] it.
pub struct SessionDialog {
    modal: Modal<SessionConfig>,
    widgets: Widgets,
    groups: TypeGroups,
    tmux_follow: TmuxNameFollow,
    /// The edited row; a new session's is the default.
    base: SessionConfig,
    folders: Vec<Folder>,
    peers: Vec<SessionConfig>,
    vbox: gtk4::Box,
}

impl SessionDialog {
    pub fn new_session(parent: &gtk4::Window, folders: &[Folder], peers: &[SessionConfig]) -> Self {
        Self::build(parent, folders, peers, &SessionConfig::default())
    }

    pub fn edit(
        parent: &gtk4::Window,
        config: &SessionConfig,
        folders: &[Folder],
        peers: &[SessionConfig],
    ) -> Self {
        let mut dialog = Self::build(parent, folders, peers, config);
        // Fills the type before the port: a type change resets the port.
        dialog.widgets.fill(config, folders);
        // A pre-fill is not a user edit, but a stored name is the user's
        // own choice and keeps winning over later renames.
        dialog
            .tmux_follow
            .fill(&dialog.widgets.tmux_name, &config.tmux_name_for_dialog());
        if config.tmux_session_name.is_some() {
            dialog.tmux_follow.overridden.set(true);
        }
        dialog.base = config.clone();
        // `set_selected` only notifies on change, so apply SSH explicitly.
        dialog.groups.apply(type_index_for(&config.session_type));
        dialog.widgets.apply_auth();
        dialog
    }

    /// Run modally; `None` on cancel. OK only closes on success: an
    /// invalid forward draft or resolution, an SSH jump host that cannot be
    /// one, or another type for a session others jump through keeps the
    /// dialog open with the error inline. A deleted jump host resolves to
    /// none through [`resolve_jump`] on save.
    ///
    /// OK saves through `save`; when that fails the dialog stays open on the
    /// reason. It then hands the keyring change, if there is one, to
    /// `secrets` with the saved id, off the UI thread; the dialog closes
    /// once that is done. A failed change leaves the session saved and the
    /// dialog open on the reason, with OK turned into Close.
    pub fn run(self, save: SaveSessionFn, secrets: SecretActions) -> Option<SessionConfig> {
        let checks = self.check_saved_secrets(&secrets.is_saved);
        let ok = gtk4::Button::with_label("OK");
        let cancel = self.modal.button("Cancel", || None);
        let failure = error_label();
        failure.set_visible(false);
        set_margins(&failure, 12);
        self.vbox.append(&failure);
        let saved = Rc::new(Cell::new(false));
        {
            let (window, result, cancel, widgets, base, folders, peers, failure) = (
                self.modal.window.clone(),
                self.modal.result.clone(),
                cancel.clone(),
                self.widgets.clone(),
                self.base.clone(),
                self.folders.clone(),
                self.peers.clone(),
                failure.clone(),
            );
            ok.connect_clicked(move |ok| {
                if saved.get() {
                    window.close();
                    return;
                }
                let fields = widgets.fields(&base);
                if widgets.refuses(&fields, &peers) {
                    return;
                }
                let mut config = config_from_fields(&fields, &folders, &peers);
                let change = widgets.secret_change();
                failure.set_visible(false);
                let id = match save(&config) {
                    Ok(id) => id,
                    Err(reason) => {
                        failure.set_text(&format!("Could not save the session: {reason}"));
                        failure.set_visible(true);
                        return;
                    }
                };
                config.id = id;
                let (name, opened_name) = (config.name.clone(), base.name.clone());
                *result.borrow_mut() = Some(config);
                let Some((secret, change)) = change else {
                    window.close();
                    return;
                };
                saved.set(true);
                ok.set_sensitive(false);
                cancel.set_sensitive(false);
                let secrets = secrets.clone();
                let work = tokio::task::spawn_blocking(move || {
                    secrets.apply(secret, &change, id, &name, &opened_name)
                });
                let (window, ok, failure) = (window.clone(), ok.clone(), failure.clone());
                gtk4::glib::spawn_future_local(async move {
                    let changed = work.await.unwrap_or_else(|err| Err(err.to_string()));
                    if let Err(message) = changed {
                        // The window may have been closed meanwhile.
                        tracing::warn!(session = id, error = %message, "keyring change failed");
                        failure.set_text(&message);
                        failure.set_visible(true);
                        ok.set_label("Close");
                        ok.set_sensitive(true);
                    } else {
                        window.close();
                    }
                });
            });
            self.modal.window.set_default_widget(Some(&ok));
        }
        let buttons = button_row(&[&cancel, &ok]);
        set_margins(&buttons, 12);
        self.vbox.append(&buttons);
        let answer = self.modal.run();
        // One still waiting would keep the closed dialog's widgets alive.
        for check in checks {
            check.abort();
        }
        answer
    }

    /// Look the edited SSH session's secrets up in the keyring; a new
    /// session has none.
    fn check_saved_secrets(&self, is_saved: &SecretSavedFn) -> Vec<gtk4::glib::JoinHandle<()>> {
        let base = &self.base;
        if base.id == 0 || !base.session_type.stores_password_on_save() {
            return Vec::new();
        }
        self.widgets
            .secrets
            .iter()
            .filter_map(|secret| secret.check_saved(is_saved, base.id, &base.name))
            .collect()
    }

    /// The widgets, with the pickers built around `config`'s values (the
    /// jump host, forwards and overrides); [`Widgets::fill`] sets the rest.
    fn build(
        parent: &gtk4::Window,
        folders: &[Folder],
        peers: &[SessionConfig],
        config: &SessionConfig,
    ) -> Self {
        let (self_id, current_jump) = (config.id, config.jump_session_id);
        let modal = Modal::new("Session", Some(parent));
        modal.window.set_default_size(560, 680);

        let mut form = FormGrid::new(12);
        let name = form.entry("Name:", "");
        let session_type = form.dropdown("Type:", &TYPE_LABELS);
        let type_message = error_label();
        type_message.set_visible(false);
        form.span(&type_message);
        let folder_names: Vec<String> = std::iter::once("None (root)".to_string())
            .chain(folder_labels(folders))
            .collect();
        let folder = form.dropdown("Folder:", &folder_names);
        let host = form.entry("Host:", "");
        // 0 is the type's default port.
        let port = form.spin("Port:", 0.0, 65535.0);
        let username = form.entry("Username:", "");
        let icon = IconPicker::new(session_type_icon(&SessionType::SSH));
        form.add("Icon:", icon.widget());

        let mut ssh = FormGrid::new(6);
        let auth = ssh.dropdown("Auth Method:", &AUTH_LABELS);
        let key_file = KeyFileField::new();
        ssh.span(key_file.widget());
        let secrets = [&PASSWORD, &KEY_PASSPHRASE].map(SecretRows::new);
        for secret in &secrets {
            ssh.span(&secret.rows);
        }
        let [_, passphrase] = secrets.clone();
        key_file.connect_checked(move |file| {
            let unencrypted = matches!(
                file,
                Some(KeyFile::Key {
                    encrypted: false,
                    ..
                })
            );
            passphrase.set_needed(!unencrypted);
        });

        let tmux = gtk4::CheckButton::with_label(TMUX_LABEL);
        ssh.span(&tmux);
        let tmux_name = ssh.entry("tmux session:", "wayterm-<session name>");
        let compression = gtk4::CheckButton::with_label(COMPRESSION_LABEL);
        compression.set_tooltip_text(Some(COMPRESSION_TOOLTIP));
        ssh.span(&compression);

        // Jump host (doc 04): one ProxyJump hop through another SSH
        // session. Depth>1 choices stay listed but are refused with an
        // inline message; a stale stored id shows the missing entry.
        let (jump_labels, jump_ids, jump_selected) =
            jump_picker_model(peers, self_id, current_jump);
        let jump = ssh.dropdown("Jump host:", &jump_labels);
        jump.set_selected(jump_selected);
        jump.set_tooltip_text(Some(
            "The SSH session to connect through (one ProxyJump hop). Depth > 1 is refused.",
        ));
        let jump_message = error_label();
        if let Some(message) = jump_error(peers, self_id, current_jump) {
            jump_message.set_text(&message);
        } else {
            jump_message.set_visible(false);
        }
        ssh.span(&jump_message);
        let last_good = Rc::new(Cell::new(jump_selected));
        let choosing = Rc::new(Cell::new(false));
        {
            let (ids, message, last_good, choosing) = (
                jump_ids.clone(),
                jump_message.clone(),
                last_good.clone(),
                choosing.clone(),
            );
            let peers = peers.to_vec();
            jump.connect_notify_local(Some("selected"), move |dropdown, _| {
                if choosing.get() {
                    return;
                }
                let desired = ids.get(dropdown.selected() as usize).copied().flatten();
                match jump_error(&peers, self_id, desired) {
                    None => {
                        message.set_visible(false);
                        message.set_text("");
                        last_good.set(dropdown.selected());
                    }
                    Some(reason) => {
                        message.set_text(&reason);
                        message.set_visible(true);
                        choosing.set(true);
                        dropdown.set_selected(last_good.get());
                        choosing.set(false);
                    }
                }
            });
        }

        // Forward rules (doc 04 §Port forwarding): the same drafts the
        // Tunnels dialog edits for a connected session.
        ssh.span(&dim_label("Port forwards (Local rules start at connect):"));
        ssh.span(&dim_label(V2_NOTE));
        let forward_rules = RuleEditor::new(None);
        ssh.span(forward_rules.widget());
        for draft in &drafts_from_rules(config.forward_rules.as_ref()) {
            forward_rules.add(draft);
        }
        let forward_add = gtk4::Button::with_label("Add forward");
        let for_add = forward_rules.clone();
        forward_add.connect_clicked(move |_| for_add.add(&ForwardRuleDraft::default()));
        ssh.span(&forward_add);
        let forward_error = error_label();
        ssh.span(&forward_error);

        let mut serial = FormGrid::new(6);
        let serial_device = serial.entry("Device:", "/dev/ttyUSB0");
        let serial_baud = serial.spin("Baud:", 50.0, 4_000_000.0);
        let serial_data_bits = serial.dropdown("Data Bits:", &SERIAL_DATA_BITS);
        let serial_parity = serial.dropdown("Parity:", &SERIAL_PARITIES);
        let serial_stop_bits = serial.dropdown("Stop Bits:", &SERIAL_STOP_BITS);
        let serial_flow_control = serial.dropdown("Flow Control:", &SERIAL_FLOW_CONTROLS);

        let mut rdp = FormGrid::new(6);
        let rdp_domain = rdp.entry("Domain:", "optional");
        let rdp_resolution = rdp.entry("Resolution:", "1024x768 (default)");
        let resolution_message = error_label();
        resolution_message.set_visible(false);
        rdp.span(&resolution_message);
        let rdp_color_depth = rdp.dropdown("Color Depth:", &RDP_COLOR_DEPTHS);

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

        let mut local = FormGrid::new(6);
        let local_shell = local.entry("Shell:", "$SHELL (default)");
        let local_working_dir = local.entry("Working Directory:", "~ (default)");

        // Overrides of the Settings rows for this session's tabs (doc 02
        // §Backend selection, §Color schemes).
        let mut terminal = FormGrid::new(6);
        let backend_picker = backend_picker(config.preferred_backend.as_deref());
        let terminal_backend = terminal.dropdown("Backend:", &backend_picker.labels);
        terminal_backend.set_selected(backend_picker.selected);
        terminal_backend.set_tooltip_text(Some(BACKEND_TOOLTIP));
        let scheme_picker = scheme_picker(config.color_scheme.as_deref());
        let color_scheme = terminal.dropdown("Color Scheme:", &scheme_picker.labels);
        color_scheme.set_selected(scheme_picker.selected);
        color_scheme.set_tooltip_text(Some(SCHEME_TOOLTIP));

        let groups = TypeGroups {
            // In TYPE_INDEX_* order.
            per_type: [
                ssh.into_group("SSH"),
                rdp.into_group("RDP"),
                vnc.into_group("VNC"),
                serial.into_group("Serial"),
                local.into_group("Local Shell"),
            ],
            terminal: terminal.into_group("Terminal"),
        };

        let widgets = Widgets {
            name,
            session_type,
            type_message,
            folder,
            host,
            port,
            username,
            auth,
            key_file,
            secrets,
            icon,
            tmux,
            tmux_name,
            compression,
            jump,
            jump_ids,
            jump_message,
            forward_rules,
            forward_error,
            serial_device,
            serial_baud,
            serial_data_bits,
            serial_parity,
            serial_stop_bits,
            serial_flow_control,
            rdp_domain,
            rdp_resolution,
            resolution_message,
            rdp_color_depth,
            local_shell,
            local_working_dir,
            terminal_backend,
            backend_picker,
            color_scheme,
            scheme_picker,
        };
        let defaults = DialogFields::default();
        widgets.serial_baud.set_value(defaults.serial_baud.into());
        for (dropdown, index) in [
            (&widgets.serial_data_bits, defaults.serial_data_bits_index),
            (&widgets.serial_parity, defaults.serial_parity_index),
            (&widgets.serial_stop_bits, defaults.serial_stop_bits_index),
            (
                &widgets.serial_flow_control,
                defaults.serial_flow_control_index,
            ),
            (&widgets.rdp_color_depth, defaults.rdp_color_depth_index),
        ] {
            dropdown.set_selected(index);
        }

        // A type change reveals its group, resets the port to its default
        // (so a stale 22 is never stored for RDP), and swaps the default
        // icon.
        let (for_type, port, icon) = (groups.clone(), widgets.port.clone(), widgets.icon.clone());
        widgets
            .session_type
            .connect_notify_local(Some("selected"), move |dropdown, _| {
                for_type.apply(dropdown.selected());
                let session_type = session_type_from_index(dropdown.selected());
                let default = session_type.default_port();
                port.set_value(default.unwrap_or(PORT_SPIN_PLACEHOLDER).into());
                icon.set_default(session_type_icon(&session_type));
            });
        groups.apply(widgets.session_type.selected());
        // The handler above only runs on a change, so a new session would
        // otherwise start at the spin's minimum (0); `fill` overrides this
        // when editing.
        let initial_type = session_type_from_index(widgets.session_type.selected());
        widgets.port.set_value(
            initial_type
                .default_port()
                .unwrap_or(PORT_SPIN_PLACEHOLDER)
                .into(),
        );

        // Not the whole of `widgets`, which holds the dropdown itself.
        let (key_file, secrets) = (widgets.key_file.clone(), widgets.secrets.clone());
        widgets
            .auth
            .connect_notify_local(Some("selected"), move |auth, _| {
                show_auth_rows(&key_file, &secrets, auth.selected());
            });
        widgets.apply_auth();

        let tmux_follow = TmuxNameFollow::default();
        let (follow, entry) = (tmux_follow.clone(), widgets.tmux_name.clone());
        widgets.name.connect_changed(move |name| {
            if !follow.overridden.get() {
                follow.fill(&entry, &default_tmux_session_name(&name.text()));
            }
        });
        let follow = tmux_follow.clone();
        widgets.tmux_name.connect_changed(move |_| {
            if !follow.programmatic.get() {
                follow.overridden.set(true);
            }
        });
        tmux_follow.fill(&widgets.tmux_name, &default_tmux_session_name(""));

        let content = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        content.append(&form.grid);
        for group in &groups.per_type {
            content.append(group);
        }
        content.append(&groups.terminal);
        // The fields scroll; `run` adds the keyring error and the buttons
        // below, where they stay in view.
        let scroller = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .child(&content)
            .build();
        let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        vbox.append(&scroller);
        modal.window.set_child(Some(&vbox));

        Self {
            modal,
            widgets,
            groups,
            tmux_follow,
            base: SessionConfig::default(),
            folders: folders.to_vec(),
            peers: peers.to_vec(),
            vbox,
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(in crate::ui) use key_file::gtk_tests as key_file_gtk_tests;

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(in crate::ui) mod gtk_tests {
    use std::cell::RefCell;
    use std::ops::ControlFlow;
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    use gtk4::glib;

    use super::secret::Saved;
    use super::*;
    use crate::transport::credentials::CredentialError;

    /// What the dialog asked its callbacks for, in order.
    type Calls = Arc<Mutex<Vec<String>>>;

    /// Edit session 7, "prod" on the key method, to its end: `step` drives
    /// the widgets from inside the nested loop until it breaks, which must
    /// have closed the dialog, or be about to. Stores are refused.
    fn run_edit(
        is_saved: SecretSavedFn,
        step: impl Fn(&Widgets, &gtk4::ApplicationWindow) -> ControlFlow<()> + 'static,
    ) -> (Option<SessionConfig>, Vec<String>) {
        let stored = SessionConfig {
            id: 7,
            name: "prod".into(),
            auth_method: Some(crate::store::model::AuthMethod::Key),
            ..Default::default()
        };
        let dialog = SessionDialog::edit(&gtk4::Window::new(), &stored, &[], &[]);
        let (widgets, window) = (dialog.widgets.clone(), dialog.modal.window.clone());
        let ticks = Cell::new(0);
        glib::timeout_add_local(Duration::from_millis(10), move || {
            ticks.set(ticks.get() + 1);
            assert!(ticks.get() < 1000, "the dialog never got there");
            match step(&widgets, &window) {
                ControlFlow::Continue(()) => glib::ControlFlow::Continue,
                ControlFlow::Break(()) => glib::ControlFlow::Break,
            }
        });
        let calls = Calls::default();
        let ui_thread = std::thread::current().id();
        let (for_save, for_store, for_forget) = (calls.clone(), calls.clone(), calls.clone());
        let answer = dialog.run(
            Box::new(move |config| {
                for_save
                    .lock()
                    .unwrap()
                    .push(format!("save {}", config.name));
                Ok(config.id)
            }),
            SecretActions {
                is_saved,
                store: Arc::new(move |id, name, secret_type, secret| {
                    assert_ne!(std::thread::current().id(), ui_thread);
                    let secret = String::from_utf8_lossy(secret);
                    let call = format!("store {id} {name} {secret_type} {secret}");
                    for_store.lock().unwrap().push(call);
                    Err(CredentialError::StoreError("locked".into()))
                }),
                forget: Arc::new(move |id, name, secret_type| {
                    assert_ne!(std::thread::current().id(), ui_thread);
                    let call = format!("forget {id} {name} {secret_type}");
                    for_forget.lock().unwrap().push(call);
                    Ok(())
                }),
            },
        );
        let calls = std::mem::take(&mut *calls.lock().unwrap());
        (answer, calls)
    }

    fn click_ok(window: &gtk4::ApplicationWindow) -> gtk4::Button {
        let ok = window.default_widget().and_downcast::<gtk4::Button>();
        let ok = ok.expect("OK is the default widget");
        ok.emit_clicked();
        ok
    }

    fn placeholder(rows: &SecretRows) -> String {
        rows.entry.placeholder_text().unwrap_or_default().into()
    }

    /// Run `dialog`, calling `act` once it is up and then closing whatever is
    /// still open. `save` stands in for the store. Returns what `act` saw and
    /// every config `save` was given. Assert on those afterwards: a panic in
    /// `act` cannot unwind through GTK.
    fn drive<T: 'static>(
        dialog: SessionDialog,
        save: impl Fn(&SessionConfig) -> Result<i64, String> + 'static,
        act: impl FnOnce(&Widgets, &gtk4::ApplicationWindow) -> T + 'static,
    ) -> (T, Vec<SessionConfig>) {
        let (widgets, window) = (dialog.widgets.clone(), dialog.modal.window.clone());
        let seen = Rc::new(RefCell::new(None));
        let for_act = seen.clone();
        glib::idle_add_local_once(move || {
            *for_act.borrow_mut() = Some(act(&widgets, &window));
            window.close();
        });
        let saved: Rc<RefCell<Vec<SessionConfig>>> = Rc::default();
        let for_save = saved.clone();
        dialog.run(
            Box::new(move |config| {
                for_save.borrow_mut().push(config.clone());
                save(config)
            }),
            SecretActions {
                is_saved: Arc::new(|_, _, _| false),
                store: Arc::new(|_, _, _, _| Ok(())),
                forget: Arc::new(|_, _, _| Ok(())),
            },
        );
        let seen = seen.borrow_mut().take().expect("the dialog was driven");
        (seen, saved.take())
    }

    /// A jump host that has since become invalid keeps the dialog open until
    /// another one, or none, is picked: saving over it would drop the jump.
    pub(in crate::ui) fn ok_waits_for_a_usable_jump_host() {
        let ssh = |id, name: &str, jump| SessionConfig {
            id,
            name: name.into(),
            jump_session_id: jump,
            ..Default::default()
        };
        // "bastion" has been given a jump host of its own since "web" chose it.
        let peers = [
            ssh(1, "gate", None),
            ssh(2, "bastion", Some(1)),
            ssh(3, "web", Some(2)),
        ];
        let parent = gtk4::Window::new();
        let dialog = SessionDialog::edit(&parent, &peers[2], &[], &peers);
        let (stayed, saved) = drive(
            dialog,
            |config| Ok(config.id),
            |w, window| {
                click_ok(window);
                let stayed = window.is_visible();
                if stayed {
                    w.jump.set_selected(0);
                    click_ok(window);
                }
                stayed
            },
        );
        assert!(stayed, "saved as {saved:?}");
        let jumps: Vec<_> = saved.iter().map(|c| c.jump_session_id).collect();
        assert_eq!(jumps, [None], "only once None (direct) is picked");
    }

    /// A session that another jumps through stays SSH: OK waits, or the one
    /// behind it could not connect any more.
    pub(in crate::ui) fn ok_keeps_a_jump_host_ssh() {
        let ssh = |id, name: &str, jump| SessionConfig {
            id,
            name: name.into(),
            jump_session_id: jump,
            ..Default::default()
        };
        let peers = [ssh(1, "bastion", None), ssh(2, "web", Some(1))];
        let parent = gtk4::Window::new();
        let dialog = SessionDialog::edit(&parent, &peers[0], &[], &peers);
        let ((stayed, told), saved) = drive(
            dialog,
            |config| Ok(config.id),
            |w, window| {
                w.session_type.set_selected(TYPE_INDEX_SERIAL);
                click_ok(window);
                let stayed = window.is_visible();
                let message = &w.type_message;
                let told = message.is_visible() && message.text().contains("“web”");
                if stayed {
                    w.session_type.set_selected(TYPE_INDEX_SSH);
                    click_ok(window);
                }
                (stayed, told)
            },
        );
        assert!(stayed, "saved as {saved:?}");
        assert!(told, "the refusal names the session behind it");
        let types: Vec<_> = saved.iter().map(|c| c.session_type.clone()).collect();
        assert_eq!(types, [SessionType::SSH]);
    }

    /// Run the main loop for `time`, long enough for a layout or a reveal.
    fn settle_for(time: Duration) {
        let until = std::time::Instant::now() + time;
        while std::time::Instant::now() < until {
            while glib::MainContext::default().iteration(false) {}
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Whether all of `label` is in the part of the scrolled fields that shows.
    fn in_view(label: &gtk4::Label) -> bool {
        let scroller = label.ancestor(gtk4::ScrolledWindow::static_type());
        let scroller = scroller.expect("the label is one of the fields");
        label.compute_bounds(&scroller).is_some_and(|at| {
            at.height() > 0.0 && at.y() >= 0.0 && at.y() + at.height() <= scroller.height() as f32
        })
    }

    /// A refusal shows: the fields scroll to it, up or down.
    pub(in crate::ui) fn a_refusal_scrolls_into_view() {
        let ssh = |id, name: &str, jump| SessionConfig {
            id,
            name: name.into(),
            jump_session_id: jump,
            ..Default::default()
        };
        let peers = [ssh(1, "bastion", None), ssh(2, "web", Some(1))];
        let parent = gtk4::Window::new();
        let dialog = SessionDialog::edit(&parent, &peers[0], &[], &peers);
        dialog.modal.window.set_default_size(560, 240);
        let (shown, saved) = drive(
            dialog,
            |config| Ok(config.id),
            |w, window| {
                let wait = Duration::from_millis(500);
                // A forward rule with nothing in it, its message far down.
                w.forward_rules.add(&ForwardRuleDraft::default());
                settle_for(wait);
                let before = in_view(&w.forward_error);
                click_ok(window);
                settle_for(wait);
                let below = in_view(&w.forward_error);

                // The type's message is near the top: start from the bottom.
                w.session_type.set_selected(TYPE_INDEX_SERIAL);
                settle_for(wait);
                let scroller = w.name.ancestor(gtk4::ScrolledWindow::static_type());
                let scroller = scroller.and_downcast::<gtk4::ScrolledWindow>();
                let adjustment = scroller.expect("the fields scroll").vadjustment();
                adjustment.set_value(adjustment.upper());
                settle_for(wait);
                click_ok(window);
                settle_for(wait);
                (before, below, in_view(&w.type_message))
            },
        );
        assert_eq!(shown, (false, true, true), "saved as {saved:?}");
    }

    /// A resolution that cannot be read keeps the dialog open: saving would
    /// put 1024×768 in place of the stored one.
    pub(in crate::ui) fn ok_waits_for_a_readable_resolution() {
        let stored = SessionConfig {
            id: 4,
            session_type: SessionType::RDP,
            rdp_width: Some(2560),
            rdp_height: Some(1440),
            ..Default::default()
        };
        let parent = gtk4::Window::new();
        let dialog = SessionDialog::edit(&parent, &stored, &[], &[]);
        let ((stayed, told), saved) = drive(
            dialog,
            |config| Ok(config.id),
            |w, window| {
                let (mut stayed, mut told) = (Vec::new(), Vec::new());
                for typed in ["1920*1080", "1920×1080", "1920x1080"] {
                    w.rdp_resolution.set_text(typed);
                    click_ok(window);
                    stayed.push(window.is_visible());
                    if !window.is_visible() {
                        break;
                    }
                    let message = &w.resolution_message;
                    told.push(message.is_visible() && message.text().contains("WIDTHxHEIGHT"));
                }
                (stayed, told)
            },
        );
        assert_eq!(stayed, [true, true, false], "saved as {saved:?}");
        assert_eq!(told, [true, true]);
        let sizes: Vec<_> = saved.iter().map(|c| (c.rdp_width, c.rdp_height)).collect();
        assert_eq!(sizes, [(Some(1920), Some(1080))]);
    }

    /// Forward rows belong to the SSH group: once another type is picked they
    /// are neither stored nor in the way of OK.
    pub(in crate::ui) fn hidden_forward_rows_do_not_hold_ok() {
        let parent = gtk4::Window::new();
        let dialog = SessionDialog::new_session(&parent, &[], &[]);
        let (stayed, saved) = drive(
            dialog,
            |_| Ok(1),
            |w, window| {
                w.forward_rules.add(&ForwardRuleDraft::default());
                click_ok(window);
                let as_ssh = window.is_visible();
                w.session_type.set_selected(TYPE_INDEX_SERIAL);
                click_ok(window);
                (as_ssh, window.is_visible())
            },
        );
        assert_eq!(stayed, (true, false), "open as SSH only");
        let kinds: Vec<_> = saved
            .iter()
            .map(|c| (&c.session_type, &c.forward_rules))
            .collect();
        assert_eq!(kinds, [(&SessionType::Serial, &None)]);
    }

    /// Whether a label on show under `widget` contains `text`.
    fn shows(widget: &gtk4::Widget, text: &str) -> bool {
        widget.is_visible()
            && (widget
                .downcast_ref::<gtk4::Label>()
                .is_some_and(|label| label.text().contains(text))
                || std::iter::successors(widget.first_child(), |child| child.next_sibling())
                    .any(|child| shows(&child, text)))
    }

    /// A save that fails keeps the dialog, and what was typed, open with the
    /// reason; OK tries again.
    pub(in crate::ui) fn a_failed_save_keeps_the_dialog_open() {
        let parent = gtk4::Window::new();
        let dialog = SessionDialog::new_session(&parent, &[], &[]);
        let full = Rc::new(Cell::new(true));
        let disk = full.clone();
        let (seen, saved) = drive(
            dialog,
            move |_| match disk.get() {
                true => Err("database or disk is full".into()),
                false => Ok(1),
            },
            move |w, window| {
                w.name.set_text("web");
                click_ok(window);
                let stayed = window.is_visible();
                let reason = shows(window.upcast_ref(), "database or disk is full");
                full.set(false);
                click_ok(window);
                (stayed, reason, window.is_visible())
            },
        );
        assert_eq!(seen, (true, true, false), "stayed, reason shown, then open");
        let names: Vec<_> = saved.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["web", "web"]);
    }

    /// An error OK showed goes once the field is fixed, also when the dialog
    /// stays open because the save failed.
    pub(in crate::ui) fn a_fixed_field_drops_its_error() {
        let parent = gtk4::Window::new();
        let dialog = SessionDialog::new_session(&parent, &[], &[]);
        let (shown, _) = drive(
            dialog,
            |_| Err("database or disk is full".into()),
            |w, window| {
                w.session_type.set_selected(TYPE_INDEX_RDP);
                ["800*600", "800x600"].map(|typed| {
                    w.rdp_resolution.set_text(typed);
                    click_ok(window);
                    w.resolution_message.is_visible()
                })
            },
        );
        assert_eq!(shown, [true, false]);
    }

    /// 0 in the Port box means the type's default (doc 09), so the box takes
    /// it.
    pub(in crate::ui) fn the_port_box_takes_zero() {
        let dialog = SessionDialog::new_session(&gtk4::Window::new(), &[], &[]);
        let port = &dialog.widgets.port;
        port.set_text("0");
        port.update();
        assert_eq!(port.value(), 0.0);
    }

    /// Auth Method shows and hides with the SSH group.
    pub(in crate::ui) fn the_auth_method_is_in_the_ssh_group() {
        let dialog = SessionDialog::new_session(&gtk4::Window::new(), &[], &[]);
        let ssh = &dialog.groups.per_type[TYPE_INDEX_SSH as usize];
        assert!(dialog.widgets.auth.is_ancestor(ssh));
    }

    pub(in crate::ui) fn a_saved_secret_shows_and_is_forgotten_on_ok_only() {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = runtime.enter();
        let ui_thread = std::thread::current().id();
        for confirm in [false, true] {
            let entries: Rc<RefCell<Vec<glib::WeakRef<gtk4::PasswordEntry>>>> = Rc::default();
            let for_step = entries.clone();
            let is_saved: SecretSavedFn = Arc::new(move |id, name, secret_type| {
                assert_ne!(std::thread::current().id(), ui_thread);
                // The keyring's oo7 backend needs it on the calling thread.
                tokio::runtime::Handle::current();
                (id, name, secret_type) == (7, "prod", "key_passphrase")
            });
            let (answer, calls) = run_edit(is_saved, move |w, window| {
                let [password, passphrase] = &w.secrets;
                assert!(!password.rows.get_visible());
                assert!(passphrase.rows.get_visible());
                if !passphrase.forget.get_visible() {
                    return ControlFlow::Continue(());
                }
                assert_eq!(placeholder(passphrase), SshSecret::placeholder(Saved::Yes));
                assert!(!password.forget.get_visible());
                w.name.set_text("renamed");
                passphrase.entry.set_text("typed, not saved");
                *for_step.borrow_mut() = w.secrets.iter().map(|s| s.entry.downgrade()).collect();
                for (label, saved) in [
                    ("Keep", Saved::ForgetOnOk),
                    ("Forget", Saved::Yes),
                    ("Keep", Saved::ForgetOnOk),
                ] {
                    passphrase.forget.emit_clicked();
                    assert_eq!(passphrase.forget.label().as_deref(), Some(label));
                    assert_eq!(placeholder(passphrase), SshSecret::placeholder(saved));
                }
                if confirm {
                    click_ok(window);
                } else {
                    window.close();
                }
                ControlFlow::Break(())
            });
            assert_eq!(answer.is_some(), confirm);
            let expected: &[&str] = if confirm {
                &["save renamed", "forget 7 prod key_passphrase"]
            } else {
                &[]
            };
            assert_eq!(calls, expected);
            while glib::MainContext::default().iteration(false) {}
            assert_eq!(entries.borrow().len(), 2);
            for entry in entries.borrow().iter() {
                assert!(
                    entry.upgrade().is_none(),
                    "the typed secret outlives the dialog"
                );
            }
        }
    }

    pub(in crate::ui) fn a_refused_passphrase_store_keeps_the_dialog_open() {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = runtime.enter();
        let clicked: RefCell<Option<gtk4::Button>> = RefCell::default();
        let (answer, calls) = run_edit(Arc::new(|_, _, _| false), move |w, window| {
            if let Some(ok) = clicked.borrow().as_ref() {
                assert!(window.is_visible(), "the reason stays on screen");
                if !ok.is_sensitive() {
                    return ControlFlow::Continue(());
                }
                assert_eq!(ok.label().as_deref(), Some("Close"));
                ok.emit_clicked();
                return ControlFlow::Break(());
            }
            let passphrase = &w.secrets[1];
            assert!(!passphrase.save.is_sensitive());
            passphrase.entry.set_text("test-secret");
            assert!(passphrase.save.is_sensitive());
            passphrase.save.set_active(true);
            let ok = click_ok(window);
            assert!(!ok.is_sensitive(), "until the keyring answers");
            *clicked.borrow_mut() = Some(ok);
            ControlFlow::Continue(())
        });
        assert!(answer.is_some(), "the session stays saved");
        assert_eq!(
            calls,
            ["save prod", "store 7 prod key_passphrase test-secret"]
        );
    }

    /// Closed before the keyring answers, and run without a tokio runtime
    /// to ask on.
    pub(in crate::ui) fn the_keyring_check_may_never_answer() {
        let shows_nothing_saved = |w: &Widgets| {
            for rows in &w.secrets {
                assert_eq!(placeholder(rows), SshSecret::placeholder(Saved::Unknown));
                assert!(!rows.forget.get_visible());
            }
        };
        let close = move |w: &Widgets, window: &gtk4::ApplicationWindow| {
            shows_nothing_saved(w);
            window.close();
            ControlFlow::Break(())
        };
        assert!(tokio::runtime::Handle::try_current().is_err());
        let unasked: SecretSavedFn = Arc::new(|_, _, _| panic!("asked without a runtime"));
        assert_eq!(run_edit(unasked, close).1, [""; 0]);

        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = runtime.enter();
        let (release, gate) = mpsc::channel::<()>();
        let gate = std::sync::Mutex::new(gate);
        let blocked: SecretSavedFn = Arc::new(move |_, _, _| {
            let _ = gate.lock().unwrap().recv();
            true
        });
        let closed: Rc<RefCell<Option<Widgets>>> = Rc::default();
        let keep = closed.clone();
        run_edit(blocked, move |w, window| {
            *keep.borrow_mut() = Some(w.clone());
            close(w, window)
        });
        drop(release);
        drop(_guard);
        drop(runtime);
        while glib::MainContext::default().iteration(false) {}
        shows_nothing_saved(closed.borrow().as_ref().expect("the step ran"));
    }

    pub(in crate::ui) fn tmux_group_entry_follows_name_until_user_edits() {
        let revealed = |g: &gtk4::Revealer| g.reveals_child();

        let parent = gtk4::Window::new();
        let dialog = SessionDialog::new_session(&parent, &[], &[]);
        let w = &dialog.widgets;
        assert_eq!(w.tmux_name.text(), "wayterm-");
        assert!(!w.tmux.is_active());
        assert!(!w.compression.is_active());
        w.name.set_text("prod");
        assert_eq!(w.tmux_name.text(), "wayterm-prod");
        w.tmux_name.set_text("wayterm-custom");
        w.name.set_text("other");
        assert_eq!(w.tmux_name.text(), "wayterm-custom", "a user edit wins");
        dialog.groups.apply(TYPE_INDEX_SSH);
        assert!(revealed(&dialog.groups.per_type[TYPE_INDEX_SSH as usize]));
        dialog.groups.apply(TYPE_INDEX_SERIAL);
        assert!(!revealed(&dialog.groups.per_type[TYPE_INDEX_SSH as usize]));

        // Edit mode: a stored name is shown in full and survives renames.
        let stored = SessionConfig {
            id: 7,
            name: "prod".into(),
            port: Some(2222),
            tmux_enabled: true,
            tmux_session_name: Some("shared".into()),
            ssh_options: Some(crate::store::model::SshOptions {
                compression: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let dialog = SessionDialog::edit(&parent, &stored, &[], &[]);
        assert_eq!(dialog.widgets.icon.icon(), None);
        assert!(dialog.widgets.tmux.is_active());
        assert!(dialog.widgets.compression.is_active());
        assert_eq!(dialog.widgets.tmux_name.text(), "wayterm-shared");
        assert_eq!(dialog.widgets.port.value(), 2222.0);
        dialog.widgets.name.set_text("renamed");
        assert_eq!(dialog.widgets.tmux_name.text(), "wayterm-shared");
        dialog.widgets.session_type.set_selected(TYPE_INDEX_LOCAL);
        assert_eq!(
            dialog.widgets.icon.shown_icon().as_deref(),
            Some("wayterm-terminal-symbolic"),
            "the default icon follows the type"
        );

        // Without a stored name, the derived one keeps following.
        let derived = SessionConfig {
            id: 8,
            name: "prod".into(),
            tmux_enabled: true,
            icon: Some("wayterm-homelab".into()),
            ..Default::default()
        };
        let dialog = SessionDialog::edit(&parent, &derived, &[], &[]);
        assert_eq!(
            dialog.widgets.icon.icon().as_deref(),
            Some("wayterm-homelab")
        );
        assert_eq!(dialog.widgets.tmux_name.text(), "wayterm-prod");
        dialog.widgets.name.set_text("renamed");
        assert_eq!(dialog.widgets.tmux_name.text(), "wayterm-renamed");
    }

    /// The fields scroll, the buttons stay outside the scroller, and the
    /// spins leave the wheel to it.
    pub(in crate::ui) fn fields_scroll_and_spins_leave_the_wheel() {
        let parent = gtk4::Window::new();
        let dialog = SessionDialog::new_session(&parent, &[], &[]);
        let w = &dialog.widgets;
        let scrolled = |widget: &gtk4::Widget| {
            widget
                .ancestor(gtk4::ScrolledWindow::static_type())
                .is_some()
        };
        assert!(scrolled(w.name.upcast_ref()));
        assert!(scrolled(dialog.groups.terminal.upcast_ref()));
        for spin in [&w.port, &w.serial_baud] {
            let wheels = spin
                .observe_controllers()
                .iter::<gtk4::glib::Object>()
                .flatten()
                .filter(|c| c.is::<gtk4::EventControllerScroll>())
                .count();
            assert_eq!(wheels, 0);
        }
        dialog.modal.window.close();
    }

    /// The warning shows for VNC only, whether the session is new or edited.
    pub(in crate::ui) fn vnc_says_it_is_not_encrypted() {
        fn says_so(widget: &gtk4::Widget) -> bool {
            if let Some(label) = widget.downcast_ref::<gtk4::Label>() {
                return label.text() == VNC_UNENCRYPTED_NOTE;
            }
            std::iter::successors(widget.first_child(), |child| child.next_sibling())
                .any(|child| says_so(&child))
        }
        let shown = |dialog: &SessionDialog| {
            dialog
                .groups
                .per_type
                .iter()
                .any(|group| group.reveals_child() && says_so(group.upcast_ref()))
        };
        let parent = gtk4::Window::new();
        let dialog = SessionDialog::new_session(&parent, &[], &[]);
        for (type_index, expected) in [
            (TYPE_INDEX_RDP, false),
            (TYPE_INDEX_VNC, true),
            (TYPE_INDEX_SSH, false),
        ] {
            dialog.widgets.session_type.set_selected(type_index);
            assert_eq!(shown(&dialog), expected, "type {type_index}");
        }
        dialog.modal.window.close();

        let vnc = SessionConfig {
            id: 6,
            session_type: SessionType::VNC,
            ..Default::default()
        };
        let dialog = SessionDialog::edit(&parent, &vnc, &[], &[]);
        assert!(shown(&dialog));
        dialog.modal.window.close();
    }

    /// The Terminal group shows for terminal types only, prefills the
    /// stored overrides, and hands the picked ones to the fields.
    pub(in crate::ui) fn terminal_overrides_prefill_and_follow_the_type() {
        let parent = gtk4::Window::new();
        let dialog = SessionDialog::new_session(&parent, &[], &[]);
        let w = &dialog.widgets;
        assert!(dialog.groups.terminal.reveals_child(), "SSH has a terminal");
        assert_eq!(w.terminal_backend.selected(), 0);
        assert_eq!(w.color_scheme.selected(), 0);
        let fields = w.fields(&dialog.base);
        assert_eq!(fields.terminal_backend, None);
        assert_eq!(fields.color_scheme, None);
        w.session_type.set_selected(TYPE_INDEX_RDP);
        assert!(!dialog.groups.terminal.reveals_child());
        w.session_type.set_selected(TYPE_INDEX_SERIAL);
        assert!(dialog.groups.terminal.reveals_child());
        dialog.modal.window.close();

        let stored = SessionConfig {
            id: 4,
            name: "box".into(),
            preferred_backend: Some("ghostty".into()),
            color_scheme: Some("Solarized".into()),
            ..Default::default()
        };
        let dialog = SessionDialog::edit(&parent, &stored, &[], &[]);
        let w = &dialog.widgets;
        assert_eq!(w.terminal_backend.selected(), 2);
        let fields = w.fields(&dialog.base);
        assert_eq!(fields.terminal_backend.as_deref(), Some("ghostty"));
        assert_eq!(
            fields.color_scheme.as_deref(),
            Some("Solarized"),
            "an unknown scheme survives an untouched save"
        );
        w.terminal_backend.set_selected(0);
        w.color_scheme.set_selected(2);
        let fields = w.fields(&dialog.base);
        assert_eq!(fields.terminal_backend, None);
        assert_eq!(fields.color_scheme.as_deref(), Some("Light"));
        dialog.modal.window.close();

        let rdp = SessionConfig {
            id: 5,
            session_type: SessionType::RDP,
            ..Default::default()
        };
        let dialog = SessionDialog::edit(&parent, &rdp, &[], &[]);
        assert!(!dialog.groups.terminal.reveals_child());
        dialog.modal.window.close();

        stored_serial_rdp_and_local_rows_read_back();
    }

    /// What fills the serial, RDP and local widgets reads back as the stored
    /// row, so none of them can take or hand back another's column. Each row
    /// has every column of its type, none at its default.
    fn stored_serial_rdp_and_local_rows_read_back() {
        use crate::store::model::RdpOptions;

        let row = |session_type, name: &str| SessionConfig {
            id: 11,
            name: name.into(),
            session_type,
            tmux_enabled: true,
            tmux_session_name: Some(format!("{name}-tmux")),
            ..Default::default()
        };
        let serial = SessionConfig {
            serial_device: Some("/dev/ttyS7".into()),
            serial_baud_rate: Some(9600),
            serial_data_bits: Some(5),
            serial_parity: Some("mark".into()),
            serial_stop_bits: Some(2),
            serial_flow_control: Some("software".into()),
            preferred_backend: Some("ghostty".into()),
            color_scheme: Some("Dark".into()),
            ..row(SessionType::Serial, "console")
        };
        let rdp = SessionConfig {
            host: Some("desk.lan".into()),
            port: Some(3390),
            username: Some("admin".into()),
            rdp_domain: Some("CORP".into()),
            rdp_width: Some(1920),
            rdp_height: Some(1200),
            rdp_color_depth: Some(16),
            rdp_compression: false,
            rdp_options: Some(RdpOptions {
                audio: true,
                clipboard: false,
                fonts: true,
                printer: false,
            }),
            ..row(SessionType::RDP, "desk")
        };
        let local = SessionConfig {
            local_shell: Some("/bin/zsh".into()),
            local_working_dir: Some("/srv".into()),
            preferred_backend: Some("vte".into()),
            color_scheme: Some("Light".into()),
            ..row(SessionType::LocalShell, "shell")
        };
        let parent = gtk4::Window::new();
        for stored in [serial, rdp, local] {
            let dialog = SessionDialog::edit(&parent, &stored, &[], &[]);
            let read = config_from_fields(&dialog.widgets.fields(&dialog.base), &[], &[]);
            assert_eq!(
                serde_json::to_value(&read).expect("json"),
                serde_json::to_value(&stored).expect("json")
            );
            dialog.modal.window.close();
        }
    }

    /// The jump picker lists SSH peers only, refuses depth>1 with a message
    /// and a revert, shows the missing entry for a stale id, and the
    /// forward editor adds rows that round-trip into drafts.
    pub(in crate::ui) fn jump_picker_and_forward_editor() {
        use crate::store::model::{ForwardKind, ForwardRule};

        let ssh = |id: i64, name: &str, jump: Option<i64>| SessionConfig {
            id,
            name: name.to_string(),
            session_type: crate::store::model::SessionType::SSH,
            jump_session_id: jump,
            ..Default::default()
        };
        let peers = vec![
            ssh(1, "bastion", None),
            ssh(2, "via-bastion", Some(1)),
            SessionConfig {
                id: 3,
                name: "win".to_string(),
                session_type: crate::store::model::SessionType::RDP,
                ..Default::default()
            },
        ];
        let parent = gtk4::Window::new();

        // New session: direct + SSH peers only (no self yet, no RDP).
        let dialog = SessionDialog::new_session(&parent, &[], &peers);
        assert_eq!(dialog.widgets.jump_ids, vec![None, Some(1), Some(2)]);
        assert_eq!(dialog.widgets.jump.selected(), 0);

        // Picking the depth>1 peer is refused: the selection reverts to
        // direct (the message text itself is covered display-free).
        dialog.widgets.jump.set_selected(2);
        assert_eq!(dialog.widgets.jump.selected(), 0, "depth>1 reverts");
        let fields = dialog.widgets.fields(&dialog.base);
        assert_eq!(fields.jump_session_id, None);

        // Picking the clean bastion sticks.
        dialog.widgets.jump.set_selected(1);
        assert_eq!(dialog.widgets.jump.selected(), 1);
        let fields = dialog.widgets.fields(&dialog.base);
        assert_eq!(fields.jump_session_id, Some(1));
        dialog.modal.window.close();

        // Edit with a stale id: the missing entry renders and is selected.
        let stale = SessionConfig {
            id: 9,
            name: "web".to_string(),
            session_type: crate::store::model::SessionType::SSH,
            jump_session_id: Some(77),
            forward_rules: Some(vec![ForwardRule {
                kind: ForwardKind::Local,
                bind_addr: "127.0.0.1".to_string(),
                bind_port: 8080,
                remote_host: "web1.lan".to_string(),
                remote_port: 80,
                enabled: true,
            }]),
            ..Default::default()
        };
        let dialog = SessionDialog::edit(&parent, &stale, &[], &peers);
        let selected = dialog.widgets.jump.selected() as usize;
        assert_eq!(dialog.widgets.jump_ids[selected], Some(77));
        let fields = dialog.widgets.fields(&dialog.base);
        assert_eq!(
            fields.jump_session_id,
            Some(77),
            "the raw picker value survives"
        );
        assert_eq!(
            config_from_fields(&fields, &[], &peers).jump_session_id,
            None,
            "saving a stale id clears it instead of violating the FK"
        );
        assert_eq!(dialog.widgets.forward_rules.rows().len(), 1);
        let fields = dialog.widgets.fields(&dialog.base);
        assert_eq!(
            fields.forward_drafts.len(),
            1,
            "stored rules load into the editor"
        );
        assert_eq!(fields.forward_drafts[0].bind_port, "8080");
        dialog.modal.window.close();
    }
}
