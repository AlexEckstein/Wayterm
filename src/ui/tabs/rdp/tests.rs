use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::rdp::CERT_ARG_PREFIX;
use crate::store::model::RdpOptions;
use crate::transport::credentials::{CredentialSource, PromptSource};

fn session() -> SessionConfig {
    SessionConfig {
        id: 7,
        name: "rdp-prod".to_string(),
        host: Some(" rdp.example.lan ".to_string()),
        port: None,
        username: Some(" ada ".to_string()),
        rdp_domain: Some(" CORP ".to_string()),
        rdp_width: None,
        rdp_height: None,
        rdp_color_depth: Some(16),
        rdp_compression: true,
        rdp_options: None,
        ..Default::default()
    }
}

#[test]
fn spec_maps_the_row_with_plan_defaults() {
    assert_eq!(DEFAULT_PORT, 3389);
    let spec = spec_from_session(&session());
    assert_eq!(spec.host, "rdp.example.lan");
    assert_eq!(spec.port, 3389);
    assert_eq!(spec.username, "ada");
    assert_eq!(spec.domain.as_deref(), Some("CORP"));
    assert_eq!((spec.width, spec.height), (1024, 768));
    assert_eq!(spec.depth, Some(16));
    assert!(!spec.audio);
    assert!(spec.clipboard && spec.fonts && spec.printer && spec.compression);
    assert_eq!(spec.pin, None);
    // Nothing optional in the row: no domain or depth, and without options
    // compression is on whatever the row's own flag says.
    let bare = spec_from_session(&SessionConfig::default());
    assert_eq!((bare.domain, bare.depth), (None, None));
    assert!(bare.compression);
}

#[test]
fn spec_honors_explicit_options_and_geometry() {
    let mut session = session();
    session.port = Some(3390);
    session.rdp_width = Some(1920);
    session.rdp_height = Some(1080);
    session.rdp_color_depth = None;
    session.rdp_compression = false;
    session.rdp_options = Some(RdpOptions {
        audio: true,
        clipboard: false,
        fonts: false,
        printer: false,
    });
    let spec = spec_from_session(&session);
    assert_eq!((spec.port, spec.width, spec.height), (3390, 1920, 1080));
    assert_eq!(spec.depth, None);
    assert!(spec.audio);
    assert!(!spec.clipboard && !spec.fonts && !spec.printer && !spec.compression);
    session.rdp_options = Some(RdpOptions {
        audio: false,
        clipboard: false,
        fonts: false,
        printer: true,
    });
    assert!(spec_from_session(&session).printer);
}

#[test]
fn version_warning_fires_below_3_20() {
    for version in ["2.0.0", "3.5.1", "3.15.0", "3.19.9"] {
        assert!(warn_below(version), "{version}");
    }
    for version in [
        "3.20.0",
        "3.20",
        "3.21.1",
        "4.0.0",
        "",
        "not-a-version",
        "three.fifteen",
        "3",
    ] {
        assert!(!warn_below(version), "{version}");
    }
}

#[test]
fn cert_texts_carry_endpoint_and_fingerprints() {
    let fp = "a".repeat(64);
    let unknown = unknown_cert_text("rdp.example.lan", 3389, &fp);
    assert!(unknown.contains("rdp.example.lan:3389"));
    assert!(unknown.contains(&fp));
    let changed = changed_cert_text("stored", "seen", "rdp.example.lan", 3390);
    assert!(changed.contains("rdp.example.lan:3390"));
    assert!(changed.contains("stored") && changed.contains("seen"));
}

#[test]
fn x_windows_are_placed_in_device_pixels() {
    assert_eq!(device_rect((10, 40), (800, 600), 1), (10, 40, 800, 600));
    assert_eq!(device_rect((10, 40), (800, 600), 2), (20, 80, 1600, 1200));
}

#[test]
fn ended_message_names_the_cause_and_tails_stderr() {
    assert_eq!(
        ended_message(Some(3), None, &[]),
        "The RDP session ended (exit code 3)."
    );
    assert_eq!(
        ended_message(None, Some(9), &[]),
        "The RDP session ended (signal 9)."
    );
    let digest = vec!["first".to_string(), "ERRCONNECT_LOGON_FAILURE".to_string()];
    let message = ended_message(Some(1), None, &digest);
    assert!(message.contains("exit code 1") && message.contains("ERRCONNECT_LOGON_FAILURE"));
}

/// When the tab is closed, in [`dial_closed`].
#[derive(Clone, Copy, Debug, PartialEq)]
enum Closed {
    Never,
    BeforeTheDial,
    DuringTheLookup,
    AtThePasswordPrompt,
    DuringTheProbe,
    AtTheCertificate,
}

/// The keyring: what a saved password lookup runs.
struct Keyring<F>(F);

impl<F> CredentialSource for Keyring<F>
where
    F: Fn() -> Option<Zeroizing<Vec<u8>>> + Send + Sync,
{
    fn lookup(&self, _: &str, _: &str) -> Option<Zeroizing<Vec<u8>>> {
        (self.0)()
    }

    fn source_name(&self) -> &str {
        "keyring"
    }
}

/// The certificate the stand-in for FreeRDP shows the probe.
fn shown_certificate() -> String {
    "a".repeat(64)
}

/// How a [`dial_stand_ins`] ended.
#[derive(Debug, PartialEq)]
enum End {
    Cancelled,
    Failed(String),
    /// With a session, whose certificate the tab compares with this.
    Started(String),
}

/// What a [`dial_stand_ins`] did.
struct Dialed {
    end: End,
    /// Each run of the stand-in for FreeRDP: `probe` or `session`, and the
    /// certificate option it was given.
    runs: Vec<(String, String)>,
    /// How often the user was asked.
    asked: usize,
}

/// Dial [`session`]'s server with stand-ins for everything outside (`saved`:
/// the keyring has the password; `trust` prepares the trust store), and close
/// the tab at `closed`.
fn dial_stand_ins(closed: Closed, saved: bool, trust: impl FnOnce(&Path)) -> Dialed {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("a directory");
    let (ran, answer) = (dir.path().join("ran"), dir.path().join("answer"));
    let db = dir.path().join("sessions.db");
    trust(&db);
    // Only the probe gets an empty password. It shows its certificate once
    // `answer` exists.
    let freerdp = dir.path().join("xfreerdp3");
    let script = format!(
        "#!/bin/sh\n\
         read -r password\n\
         for arg; do case $arg in /cert*) cert=\"$cert $arg\" ;; esac; done\n\
         if [ -z \"$password\" ]; then\n\
           echo \"probe$cert\" >>'{ran}'\n\
           while [ ! -e '{answer}' ]; do sleep 0.05; done\n\
           echo 'Thumbprint: {fingerprint}' >&2\n\
         else\n\
           echo \"session$cert\" >>'{ran}'\n\
         fi\n",
        ran = ran.display(),
        answer = answer.display(),
        fingerprint = shown_certificate(),
    );
    std::fs::write(&freerdp, script).expect("the fake FreeRDP");
    std::fs::set_permissions(&freerdp, std::fs::Permissions::from_mode(0o755)).expect("chmod");

    let cancel = CancellationToken::new();
    let close_at = {
        let cancel = cancel.clone();
        move |now| {
            if closed == now {
                cancel.cancel();
            }
        }
    };
    let asked = Arc::new(AtomicUsize::new(0));
    let password = || Zeroizing::new(b"secret".to_vec());
    let (at_lookup, at_prompt, prompted) = (close_at.clone(), close_at.clone(), asked.clone());
    let creds = CredentialManager::new(vec![
        Box::new(Keyring(move || {
            at_lookup(Closed::DuringTheLookup);
            saved.then(password)
        })),
        Box::new(PromptSource::new(Arc::new(move |_, _| {
            prompted.fetch_add(1, Ordering::SeqCst);
            at_prompt(Closed::AtThePasswordPrompt);
            Some(password())
        }))),
    ]);
    let (at_certificate, shown) = (close_at.clone(), asked.clone());
    let env = DialEnv {
        freerdp: Ok(freerdp.to_str().expect("a UTF-8 path").to_string()),
        db,
        ask: Box::new(move |host, port, seen, _| {
            shown.fetch_add(1, Ordering::SeqCst);
            at_certificate(Closed::AtTheCertificate);
            Some(AcceptRecord {
                host: host.to_string(),
                port,
                fingerprint: seen.to_string(),
            })
        }),
    };

    close_at(Closed::BeforeTheDial);
    if closed != Closed::DuringTheProbe {
        std::fs::write(&answer, "").expect("answer");
    }
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let base = spec_from_session(&session());
    let token = cancel.clone();
    let dialing = runtime.spawn_blocking(move || dial(&env, base, None, &creds, &token));
    if closed == Closed::DuringTheProbe {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !ran.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.cancel();
        std::fs::write(&answer, "").expect("answer");
    }
    let end = match runtime.block_on(dialing).expect("the dial") {
        Dial::Cancelled => End::Cancelled,
        Dial::Failed(why) => End::Failed(why),
        Dial::Ready(ready) => {
            let session = runtime.block_on(ready.runner).expect("the runner");
            session.expect("the session process");
            End::Started(ready.pinned)
        }
    };
    let ran = std::fs::read_to_string(&ran).unwrap_or_default();
    let runs = ran
        .lines()
        .map(|line| {
            let (what, certificate) = line.split_once(' ').unwrap_or((line, ""));
            (what.to_string(), certificate.to_string())
        })
        .collect();
    Dialed {
        end,
        runs,
        asked: asked.load(Ordering::SeqCst),
    }
}

/// [`dial_stand_ins`] for a server never seen before. Returns whether the dial
/// ended cancelled, what it started FreeRDP for, and how often it asked the
/// user.
fn dial_closed(closed: Closed, saved: bool) -> (bool, String, usize) {
    let dialed = dial_stand_ins(closed, saved, |_| {});
    let ran = dialed.runs.iter().map(|(what, _)| what.as_str());
    let ran = ran.collect::<Vec<_>>().join(", ");
    (dialed.end == End::Cancelled, ran, dialed.asked)
}

/// A run of the stand-in for FreeRDP, held to `fingerprint`.
fn run_of(what: &str, fingerprint: &str) -> (String, String) {
    (what.to_string(), format!("{CERT_ARG_PREFIX}{fingerprint}"))
}

#[test]
fn the_session_is_held_to_the_certificate_accepted_at_first_contact() {
    let dialed = dial_stand_ins(Closed::Never, true, |_| {});
    let accepted = shown_certificate();
    assert_eq!(
        dialed.runs,
        [
            run_of("probe", PROBE_FINGERPRINT),
            run_of("session", &accepted)
        ]
    );
    assert_eq!(dialed.end, End::Started(accepted));
    assert_eq!(dialed.asked, 1);
}

#[test]
fn a_stored_pin_starts_the_session_with_no_probe_and_no_question() {
    let fingerprint = "b".repeat(64);
    let damaged = format!("{fingerprint},more");
    for (stored, held_to) in [
        (&fingerprint, fingerprint.as_str()),
        // Not a fingerprint: held to one no certificate has, so that the tab
        // finds the certificate changed.
        (&damaged, PROBE_FINGERPRINT),
    ] {
        let dialed = dial_stand_ins(Closed::Never, true, |db| {
            rdp_trust_record(db, "rdp.example.lan", DEFAULT_PORT, stored).expect("record");
        });
        assert_eq!(dialed.runs, [run_of("session", held_to)], "{stored}");
        assert_eq!(dialed.end, End::Started(stored.clone()));
        assert_eq!(dialed.asked, 0, "{stored}");
    }
}

#[test]
fn an_unreadable_trust_store_starts_nothing() {
    // A directory where the database should be, with or without a saved
    // password: nothing is asked and nothing is run before the refusal.
    for saved in [false, true] {
        let dialed = dial_stand_ins(Closed::Never, saved, |db| {
            std::fs::create_dir(db).expect("a directory");
        });
        assert!(
            matches!(&dialed.end, End::Failed(why) if why.starts_with("RDP trust store unreadable")),
            "{saved}: {:?}",
            dialed.end
        );
        assert_eq!(dialed.runs, [], "saved password: {saved}");
        assert_eq!(dialed.asked, 0, "saved password: {saved}");
    }
}

#[test]
fn a_cancelled_attempt_asks_nothing_more_and_starts_nothing_more() {
    let outcome = |cancelled, ran: &str, asked| (cancelled, ran.to_string(), asked);
    // Left open, it asks and starts all it has to.
    let open = outcome(false, "probe, session", 2);
    assert_eq!(dial_closed(Closed::Never, false), open);
    let open = outcome(false, "probe, session", 1);
    assert_eq!(dial_closed(Closed::Never, true), open);

    for (closed, saved, ran, asked) in [
        (Closed::BeforeTheDial, false, "", 0),
        (Closed::DuringTheLookup, false, "", 0),
        (Closed::DuringTheLookup, true, "", 0),
        (Closed::AtThePasswordPrompt, false, "", 1),
        (Closed::DuringTheProbe, true, "probe", 0),
        (Closed::AtTheCertificate, true, "probe", 1),
    ] {
        assert_eq!(
            dial_closed(closed, saved),
            outcome(true, ran, asked),
            "{closed:?}, password saved: {saved}"
        );
    }
}

#[test]
fn a_relaunch_that_cannot_start_leaves_wayterm_running() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let dir = tempfile::tempdir().expect("a directory");
    // As Linux names the running program once a package upgrade replaced it.
    let missing = dir.path().join("wayterm (deleted)");
    for (program, why) in [
        (Ok(missing), "wayterm (deleted) could not be started"),
        (
            Err(io::Error::other("no /proc")),
            "cannot be found: no /proc",
        ),
        // It starts, then ends before it has a display.
        (Ok(PathBuf::from("/bin/false")), "exit status: 1"),
    ] {
        let mut quit = false;
        let outcome = runtime.block_on(relaunch(program, Vec::new(), || quit = true));
        assert!(!quit, "quit with nothing to take over ({why})");
        let reason = outcome.expect_err("a failed relaunch");
        assert!(reason.contains(why), "{reason}");
    }
}

#[test]
fn a_relaunch_quits_once_the_new_instance_is_ready() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    // Ready only as the relaunch must start it, and only after a moment.
    let successor = r#"[ "$0" = --relaunched ] && [ "$GDK_BACKEND" = x11 ] || exit 3
        sleep 0.3
        printf 'ready\n' >&0"#;
    let args = vec!["-c".into(), successor.into()];
    let started = std::time::Instant::now();
    let mut quit_after = None;
    let outcome = runtime.block_on(relaunch(Ok("/bin/sh".into()), args, || {
        quit_after = Some(started.elapsed());
    }));
    outcome.expect("the relaunch");
    let quit_after = quit_after.expect("the old instance stayed");
    assert!(
        quit_after >= Duration::from_millis(300),
        "quit before the new instance was ready: {quit_after:?}"
    );
}
