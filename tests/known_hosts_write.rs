//! A host key whose known_hosts entry cannot be written is refused (doc 04
//! §Host key verification). A test binary of its own: the file size limit it
//! sets, which stands in for a full disk, holds for the whole process.

mod common;

use std::sync::Arc;

use wayterm::store::model::HostKeyPolicy;
use wayterm::transport::hostkey::{HostKeyDecision, HostKeyFacts, HostKeyVerifier};

const OTHER_HOST: &str = "other.test ssh-ed25519 \
     AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ\n";

/// Run `work` while no file may grow past `bytes`.
fn with_file_size_limit<T>(bytes: u64, work: impl FnOnce() -> T) -> T {
    let mut before = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: plain calls on structs of our own. With the signal ignored, a
    // write past the limit fails instead of ending the process.
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut before), 0);
        let limit = libc::rlimit {
            rlim_cur: bytes,
            ..before
        };
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
    }
    let done = work();
    // SAFETY: as above.
    unsafe { assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &before), 0) };
    done
}

#[test]
fn a_key_that_cannot_be_written_to_known_hosts_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let key = common::host_key().public_key().clone();
    let facts = HostKeyFacts {
        host: "box.test".into(),
        port: 22,
        key_type: "ssh-ed25519".into(),
        fingerprint_sha256: String::new(),
    };
    for policy in [HostKeyPolicy::Strict, HostKeyPolicy::AcceptNew] {
        // No room for the entry, and room for only the start of it.
        for room in [0, 40] {
            let path = dir.path().join(format!("known_hosts-{policy:?}-{room}"));
            std::fs::write(&path, OTHER_HOST).unwrap();
            let verifier = HostKeyVerifier::new(
                policy.clone(),
                Arc::new(|_| HostKeyDecision::AcceptAndSave),
                Some(Arc::from(path.clone())),
            );
            let limit = OTHER_HOST.len() as u64 + room;
            let decision = with_file_size_limit(limit, || verifier.verify(&facts, &key));
            assert_eq!(
                decision,
                HostKeyDecision::Reject,
                "{policy:?} with room for {room} more bytes"
            );
            // Part of an entry would read as another key of the host's.
            assert_eq!(std::fs::read_to_string(&path).unwrap(), OTHER_HOST);
        }
    }
}
