//! Display-free checks for the RDP tab (doc 08 §RDP) from outside the
//! crate: the tie-in of the mapping the GTK handlers call with the
//! `rdp::process` argv contract, and the refusal of FreeRDP 2. The mapping
//! itself has the tab's unit tests. No GTK widgets are built here. The live
//! rig hook at the bottom is `#[ignore]`-gated on `RDP_TEST_*`.

use std::time::Duration;

use wayterm::rdp::{CERT_ARG_PREFIX, build_args};
use wayterm::store::model::{RdpOptions, SessionConfig, SessionType};
use wayterm::ui::tabs::rdp::{freerdp_too_old_text, spec_from_session};

fn session() -> SessionConfig {
    SessionConfig {
        id: 11,
        name: "rdp-prod".to_string(),
        session_type: SessionType::RDP,
        host: Some("rdp.example.lan".to_string()),
        username: Some("ada".to_string()),
        rdp_domain: Some("CORP".to_string()),
        rdp_width: Some(1920),
        rdp_height: Some(1080),
        rdp_color_depth: Some(32),
        rdp_compression: true,
        rdp_options: Some(RdpOptions {
            audio: false,
            clipboard: true,
            fonts: true,
            printer: false,
        }),
        ..Default::default()
    }
}

#[test]
fn freerdp_2_is_refused_with_what_to_install() {
    for old in ["2.0.0", "2.11.7"] {
        assert!(!wayterm::rdp::is_supported_version(old), "{old}");
    }
    let text = freerdp_too_old_text("xfreerdp", "2.11.7");
    assert!(text.contains("xfreerdp is FreeRDP 2.11.7"), "{text}");
    assert!(text.contains("FreeRDP 3 or later"), "{text}");
    assert!(text.contains("xfreerdp3"), "{text}");
}

#[test]
fn spec_ties_into_the_argv_contract() {
    // The mapping end to `build_args`' pinned argv: flag names and order come from
    // there (notably `/parent-window:`, never `-id` suffixed).
    let spec = spec_from_session(&session(), None);
    let args = build_args(&spec, Some(0x200004));
    assert_eq!(
        args,
        vec![
            "/v:rdp.example.lan:3389",
            "/u:ada",
            "/d:CORP",
            "/w:1920",
            "/h:1080",
            "/bpp:32",
            "/from-stdin:force",
            "/sec:rdp:off",
            "+clipboard",
            "+fonts",
            "+compression",
            "/parent-window:2097156",
        ]
    );
    // Defaults row, top-level window: no bpp, no domain, no parent flag.
    let plain = spec_from_session(
        &SessionConfig {
            session_type: SessionType::RDP,
            host: Some("h".to_string()),
            username: Some("u".to_string()),
            ..Default::default()
        },
        None,
    );
    let args = build_args(&plain, None);
    assert!(args.iter().all(|a| !a.starts_with("/bpp:")));
    assert!(args.iter().all(|a| !a.starts_with("/parent-window")));
    assert!(args.iter().all(|a| !a.contains("parent-window-id")));
}

/// Real-server RDP test. Skips unless `RDP_TEST_HOST`, `RDP_TEST_PORT`,
/// `RDP_TEST_USER`, `RDP_TEST_PASSWORD` and `RDP_TEST_FINGERPRINT` (lowercase
/// hex, no colons) are set. Runs the pinned spec through a real `RdpProcess`
/// against the rig and expects the 15 s heuristic's `Connected`.
/// Password is read from the environment only — it never appears here.
#[tokio::test]
#[ignore = "needs the RDP rig; set RDP_TEST_* to run it"]
async fn rdp_view_live_against_rig() {
    use wayterm::rdp::{CertDecision, RdpProcess, RdpProcessEvent, decide};
    use zeroize::Zeroizing;

    let read = |name: &str| std::env::var(name).ok();
    let (Some(host), Some(port), Some(user), Some(password), Some(fingerprint)) = (
        read("RDP_TEST_HOST"),
        read("RDP_TEST_PORT"),
        read("RDP_TEST_USER"),
        read("RDP_TEST_PASSWORD"),
        read("RDP_TEST_FINGERPRINT"),
    ) else {
        println!(
            "Skipping RDP live test: set RDP_TEST_HOST, RDP_TEST_PORT, \
             RDP_TEST_USER, RDP_TEST_PASSWORD and RDP_TEST_FINGERPRINT."
        );
        return;
    };
    let port: u16 = port.parse().expect("RDP_TEST_PORT is a port");
    let session = SessionConfig {
        session_type: SessionType::RDP,
        host: Some(host),
        port: Some(port),
        username: Some(user),
        ..Default::default()
    };
    // The rig fingerprint must be pinned before spawn (TOFU pass-through).
    let token = match decide(None, Some(&fingerprint)) {
        CertDecision::AcceptAndRecord { fingerprint } => {
            format!("{CERT_ARG_PREFIX}{fingerprint}")
        }
        unexpected => panic!("TOFU decision for the rig fingerprint: {unexpected:?}"),
    };
    let (binary, version) =
        wayterm::rdp::probe_binary().expect("xfreerdp on PATH for the live test");
    println!("live against {binary} {version}");
    let spec = spec_from_session(&session, Some(token));
    let proc = std::sync::Arc::new(tokio::sync::Mutex::new(RdpProcess::new(
        binary, &spec, None,
    )));
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let secret = Zeroizing::new(password.into_bytes());
    let runner = {
        let proc = std::sync::Arc::clone(&proc);
        tokio::spawn(async move { proc.lock().await.run(&secret, tx).await })
    };
    // The 15 s heuristic fires Connected while the session is up; then we
    // tear it down the way the tab does. `run` holds the process lock for
    // the whole session, so the runner is aborted before `terminate`.
    match tokio::time::timeout(Duration::from_secs(60), rx.recv()).await {
        Ok(Some(RdpProcessEvent::Connected)) => {}
        other => panic!("expected Connected from the rig, got {other:?}"),
    }
    runner.abort();
    tokio::time::timeout(Duration::from_secs(15), async {
        proc.lock().await.terminate().await;
    })
    .await
    .expect("terminate finishes once the runner is aborted");
    assert_eq!(rx.recv().await, None, "the aborted runner sends nothing");
}
