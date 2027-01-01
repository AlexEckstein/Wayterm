use super::*;
use crate::store::model::SessionHostKey;

pub(crate) fn params(host: &str) -> ConnectParams {
    ConnectParams {
        host: host.to_string(),
        port: 22,
        username: "u".to_string(),
    }
}

pub(crate) fn host_key(key: &str) -> SessionHostKey {
    SessionHostKey {
        key_type: "ssh-ed25519".to_string(),
        key: key.to_string(),
    }
}

/// A hop under `policy` whose session trusts `keys`.
pub(crate) fn hop(policy: crate::store::model::HostKeyPolicy, keys: &[&str]) -> HopAuth {
    use crate::transport::hostkey::{HostKeyDecision, SessionKeySet};
    HopAuth {
        method: AuthMethod::None,
        creds: CredentialManager::new(Vec::new()),
        verifier: HostKeyVerifier::new(policy, Arc::new(|_| HostKeyDecision::Reject), None)
            .with_session_keys(SessionKeySet::new(keys.iter().map(|key| host_key(key)))),
        responder: None,
        keepalive: Keepalive::default(),
        compression: false,
    }
}

pub(crate) fn session(id: i64, name: &str, jump: Option<i64>) -> SessionConfig {
    SessionConfig {
        id,
        name: name.to_string(),
        host: Some("example.test".to_string()),
        port: Some(22),
        username: Some("user".to_string()),
        jump_session_id: jump,
        ..SessionConfig::default()
    }
}

#[test]
fn hop_params_trims_defaults_to_port_22_and_rejects_blanks() {
    let mut cfg = session(1, "s", None);
    cfg.port = None;
    let params = hop_params(&cfg).unwrap();
    assert_eq!(params.port, 22);

    cfg.host = Some(" h ".to_string());
    cfg.username = Some("u ".to_string());
    let params = hop_params(&cfg).unwrap();
    assert_eq!((params.host, params.username), ("h".into(), "u".into()));

    cfg.host = Some("   ".to_string());
    assert!(matches!(
        hop_params(&cfg),
        Err(TransportError::ConnectionFailed(_))
    ));
    cfg.host = Some("h".to_string());
    cfg.username = None;
    assert!(matches!(
        hop_params(&cfg),
        Err(TransportError::ConnectionFailed(_))
    ));
}

#[test]
fn auth_methods_map_without_secrets() {
    let mut cfg = session(1, "s", None);
    cfg.key_path = Some("/k/id_ed25519".into());
    for (stored, expected) in [
        (None, "Password(\"\")"),
        (Some(StoredMethod::Password), "Password(\"\")"),
        (
            Some(StoredMethod::Key),
            "Key { path: \"/k/id_ed25519\", passphrase: None }",
        ),
        (Some(StoredMethod::Agent), "Agent"),
        (
            Some(StoredMethod::KeyboardInteractive),
            "KeyboardInteractive",
        ),
        (Some(StoredMethod::None), "None"),
    ] {
        cfg.auth_method = stored;
        assert_eq!(format!("{:?}", hop_auth_method(&cfg)), expected);
    }
}

#[test]
fn a_key_path_under_the_home_tilde_is_expanded() {
    let mut cfg = session(1, "s", None);
    cfg.auth_method = Some(StoredMethod::Key);
    let home = Some(Path::new("/home/u"));
    for (stored, dialed) in [
        (Some("~/.ssh/id_ed25519"), "/home/u/.ssh/id_ed25519"),
        (Some("/k/id_ed25519"), "/k/id_ed25519"),
        (Some("~other/id_ed25519"), "~other/id_ed25519"),
        (None, ""),
    ] {
        cfg.key_path = stored.map(str::to_string);
        match auth_method_in_home(&cfg, home) {
            AuthMethod::Key { path, .. } => assert_eq!(path, dialed),
            other => panic!("expected the key method, got {other:?}"),
        }
    }
}

#[test]
fn keepalive_reads_stored_options_over_the_default() {
    let options = |interval, count| SshOptions {
        compression: false,
        keepalive_interval: interval,
        keepalive_count: count,
        ssh_w_fallback: false,
    };
    let default = Keepalive::default();
    assert_eq!(Keepalive::from_options(None), default);
    assert_eq!(Keepalive::from_options(Some(&options(None, None))), default);
    assert_eq!(
        Keepalive::from_options(Some(&options(Some(30), Some(5)))),
        Keepalive {
            interval: Some(Duration::from_secs(30)),
            max: 5,
        }
    );
    assert_eq!(
        Keepalive::from_options(Some(&options(Some(0), None))),
        Keepalive {
            interval: None,
            max: default.max,
        }
    );
}

#[test]
fn keepalives_allow_one_interval_of_silence_more_than_they_count() {
    let secs = Duration::from_secs;
    let allowed = |interval, max| Keepalive { interval, max }.allowed_silence();
    assert_eq!(Keepalive::default().allowed_silence(), Some(secs(60)));
    assert_eq!(allowed(Some(secs(1)), 2), Some(secs(3)));
    // Probes that are off, or that never close the session, limit nothing.
    assert_eq!(allowed(None, 3), None);
    assert_eq!(allowed(Some(secs(15)), 0), None);
    // No count makes the time shorter by running over.
    assert_eq!(
        allowed(Some(secs(1)), usize::MAX),
        Some(secs(u32::MAX.into()))
    );
}

#[test]
fn client_config_carries_the_keepalive_and_the_hosts_key_types() {
    let dir = tempfile::tempdir().unwrap();
    let known_hosts = dir.path().join("known_hosts");
    std::fs::write(&known_hosts, "a ssh-rsa AAAAB3NzaC1yc2E\n").unwrap();
    let auth = HopAuth {
        method: AuthMethod::None,
        creds: CredentialManager::new(Vec::new()),
        verifier: HostKeyVerifier::new(
            crate::store::model::HostKeyPolicy::Strict,
            Arc::new(|_| crate::transport::hostkey::HostKeyDecision::Reject),
            Some(Arc::from(known_hosts)),
        ),
        responder: None,
        keepalive: Keepalive {
            interval: Some(Duration::from_secs(7)),
            max: 2,
        },
        compression: false,
    };
    let config = client_config(&params("a"), &auth);
    assert_eq!(config.keepalive_interval, Some(Duration::from_secs(7)));
    assert_eq!(config.keepalive_max, 2);
    assert!(matches!(
        config.preferred.key[0],
        russh::keys::Algorithm::Rsa { .. }
    ));
    let unknown = client_config(&params("b"), &auth);
    assert_eq!(unknown.preferred.key[0], Preferred::DEFAULT.key[0]);
    let sha1 = russh::keys::Algorithm::Rsa { hash: None };
    for config in [config, unknown] {
        assert!(!config.preferred.key.contains(&sha1));
    }
}

/// russh's own offer, in its order, plus groups 16 and 18 before group 14.
#[test]
fn client_config_offers_dh_groups_16_and_18_before_14() {
    use russh::kex::{DH_G14_SHA256, DH_G16_SHA512, DH_G18_SHA512};
    let auth = hop(crate::store::model::HostKeyPolicy::Strict, &[]);
    let offer = client_config(&params("a"), &auth).preferred.kex.to_vec();
    let at = offer
        .iter()
        .position(|name| *name == DH_G16_SHA512)
        .unwrap();
    assert_eq!(
        offer[at..at + 3],
        [DH_G16_SHA512, DH_G18_SHA512, DH_G14_SHA256]
    );
    let mut rest = offer;
    rest.drain(at..at + 2);
    assert_eq!(rest, *Preferred::DEFAULT.kex);
}

/// Off offers only `none`; on puts delayed zlib first and keeps `none`
/// for servers without it.
#[test]
fn client_config_offers_compression_only_when_asked() {
    use russh::compression::{NONE, ZLIB_LEGACY};
    let off = hop(crate::store::model::HostKeyPolicy::Strict, &[]);
    assert_eq!(
        &*client_config(&params("a"), &off).preferred.compression,
        &[NONE]
    );
    let on = HopAuth {
        compression: true,
        ..off
    };
    assert_eq!(
        &*client_config(&params("a"), &on).preferred.compression,
        &[ZLIB_LEGACY, NONE]
    );
}

#[test]
fn connect_error_classifies_host_key_rejection() {
    let rejected = connect_error(
        "example.test",
        HandlerError::HostKeyRejected("example.test".into()),
    );
    assert!(matches!(rejected, TransportError::HostKeyRejected(h) if h == "example.test"));

    let unknown = connect_error("example.test", russh::Error::UnknownKey.into());
    assert!(matches!(unknown, TransportError::HostKeyRejected(_)));

    // A message that merely reads like a rejection is still a failure.
    let lookalike = russh::Error::from(std::io::Error::other("host key rejected for x"));
    let lookalike = connect_error("example.test", lookalike.into());
    assert!(matches!(lookalike, TransportError::ConnectionFailed(_)));

    let failed = connect_error("example.test", russh::Error::SendError.into());
    assert!(matches!(failed, TransportError::ConnectionFailed(_)));
    let certificate = connect_error("example.test", HandlerError::HostCertificate);
    assert!(
        matches!(certificate, TransportError::ConnectionFailed(m) if m.contains("certificate"))
    );
}
