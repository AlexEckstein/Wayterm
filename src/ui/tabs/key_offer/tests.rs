use super::*;

fn password_session() -> SessionConfig {
    SessionConfig {
        id: 4,
        name: "web".into(),
        auth_method: Some(AuthMethod::Password),
        ..Default::default()
    }
}

/// Facts that offer the setup for `session`.
fn offered(session: &SessionConfig) -> Facts<'_> {
    Facts {
        newly_opened: true,
        tab: session,
        row: Some(session),
        offer_on: true,
        declined: &[],
        can_set_up: true,
    }
}

#[test]
fn a_password_sign_in_the_user_started_offers_the_setup() {
    let session = password_session();
    assert!(offered(&session).offer());
    let unset = SessionConfig {
        auth_method: None,
        ..password_session()
    };
    assert!(offered(&unset).offer(), "unset means password");
}

#[test]
fn each_condition_alone_withholds_the_offer() {
    let session = password_session();
    let facts = || offered(&session);
    let with_key = SessionConfig {
        auth_method: Some(AuthMethod::Key),
        ..password_session()
    };
    let withheld = [
        (
            "a reconnect or a restored tab",
            Facts {
                newly_opened: false,
                ..facts()
            },
        ),
        (
            "a deleted row",
            Facts {
                row: None,
                ..facts()
            },
        ),
        (
            "the row has a key by now",
            Facts {
                row: Some(&with_key),
                ..facts()
            },
        ),
        (
            "the tab signed in with a key",
            Facts {
                tab: &with_key,
                ..facts()
            },
        ),
        (
            "turned off",
            Facts {
                offer_on: false,
                ..facts()
            },
        ),
        (
            "declined",
            Facts {
                declined: &[1, 4],
                ..facts()
            },
        ),
        (
            "no dialog to open",
            Facts {
                can_set_up: false,
                ..facts()
            },
        ),
    ];
    for (why, facts) in withheld {
        assert!(!facts.offer(), "{why}");
    }
    let others = Facts {
        declined: &[1, 5],
        ..facts()
    };
    assert!(others.offer(), "other sessions declined");
}

#[test]
fn only_saved_ssh_sessions_with_a_password_are_offered() {
    for auth_method in [
        AuthMethod::Key,
        AuthMethod::Agent,
        AuthMethod::KeyboardInteractive,
        AuthMethod::None,
    ] {
        let session = SessionConfig {
            auth_method: Some(auth_method.clone()),
            ..password_session()
        };
        assert!(!offered(&session).offer(), "{auth_method:?}");
    }
    for session_type in [
        SessionType::RDP,
        SessionType::VNC,
        SessionType::Serial,
        SessionType::LocalShell,
    ] {
        let session = SessionConfig {
            session_type: session_type.clone(),
            ..password_session()
        };
        assert!(!offered(&session).offer(), "{session_type:?}");
    }
    let unsaved = SessionConfig {
        id: 0,
        ..password_session()
    };
    assert!(!offered(&unsaved).offer());
}

#[test]
fn declined_sessions_add_up_once_each_and_clear() {
    let store = SessionStore::in_memory().expect("in-memory store");
    assert!(declined(&store).is_empty());
    for id in [3, 8, 3] {
        decline(&store, id).expect("save");
    }
    assert_eq!(declined(&store), [3, 8]);
    clear_declined(&store).expect("save");
    assert!(declined(&store).is_empty());
}

#[test]
fn an_unreadable_declined_row_is_empty_and_recovers() {
    let store = SessionStore::in_memory().expect("in-memory store");
    for broken in ["", "7", "[1,", "[\"a\"]", "{\"id\":1}"] {
        store
            .set_setting(KEY_SETUP_DECLINED_SETTING, broken)
            .expect("save");
        assert!(declined(&store).is_empty(), "{broken:?}");
    }
    decline(&store, 5).expect("save");
    assert_eq!(declined(&store), [5]);
}
