use russh::keys::signature::Signer;
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::ssh_key::private::KeypairData;
use russh::keys::{HashAlg, PrivateKey};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

use super::*;

/// A throwaway key, generated per run so none is committed.
pub(in crate::transport::auth) fn random_key() -> PrivateKey {
    use std::io::Read;
    let mut seed = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut urandom| urandom.read_exact(&mut seed))
        .expect("read /dev/urandom");
    PrivateKey::from(Ed25519Keypair::from_seed(&seed))
}

/// A throwaway RSA key; `None` where `ssh-keygen` is missing.
pub(in crate::transport::auth) fn random_rsa_key() -> Option<PrivateKey> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rsa");
    let generated = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "rsa", "-b", "2048", "-N", "", "-C", "", "-f"])
        .arg(&path)
        .status()
        .is_ok_and(|status| status.success());
    if !generated {
        println!("Skipping: no ssh-keygen to make an RSA key");
        return None;
    }
    Some(russh::keys::load_secret_key(&path, None).expect("load the generated key"))
}

fn put_string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u32).to_be_bytes());
    out.extend(bytes);
}

fn take_string(bytes: &[u8]) -> (&[u8], &[u8]) {
    let (len, rest) = bytes.split_at(4);
    rest.split_at(u32::from_be_bytes(len.try_into().unwrap()) as usize)
}

/// An agent on `path` holding `keys`: lists them and signs (the two
/// requests of draft-miller-ssh-agent a client makes here).
pub(in crate::transport::auth) fn serve_agent(path: &Path, keys: Vec<PrivateKey>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let listener = UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            while let Ok(len) = stream.read_u32().await {
                let mut request = vec![0; len as usize];
                stream.read_exact(&mut request).await.unwrap();
                let reply = answer(&request, &keys);
                stream.write_u32(reply.len() as u32).await.unwrap();
                stream.write_all(&reply).await.unwrap();
            }
        }
    });
}

fn answer(request: &[u8], keys: &[PrivateKey]) -> Vec<u8> {
    const LIST: u8 = 11;
    const SIGN: u8 = 13;
    let blob = |key: &PrivateKey| key.public_key().to_bytes().unwrap();
    match request[0] {
        LIST => {
            let mut reply = vec![12];
            reply.extend((keys.len() as u32).to_be_bytes());
            for key in keys {
                put_string(&mut reply, &blob(key));
                put_string(&mut reply, b"a comment");
            }
            reply
        }
        SIGN => {
            let (wanted, rest) = take_string(&request[1..]);
            let (data, flags) = take_string(rest);
            let key = keys.iter().find(|key| blob(key) == wanted).unwrap();
            let signature = match key.key_data() {
                KeypairData::Rsa(rsa) => {
                    let hash = match flags {
                        [0, 0, 0, 2] => Some(HashAlg::Sha256),
                        [0, 0, 0, 4] => Some(HashAlg::Sha512),
                        _ => None,
                    };
                    Signer::try_sign(&(rsa, hash), data).unwrap()
                }
                _ => Signer::try_sign(key, data).unwrap(),
            };
            let mut encoded = Vec::new();
            put_string(&mut encoded, signature.algorithm().as_str().as_bytes());
            put_string(&mut encoded, signature.as_bytes());
            let mut reply = vec![14];
            put_string(&mut reply, &encoded);
            reply
        }
        other => panic!("unexpected agent request {other}"),
    }
}

/// The keys of the agent found, by comparable key data.
async fn found(identities: &Identities) -> Result<Vec<Vec<u8>>, &'static str> {
    let agent = identities.open_agent().await?;
    Ok(agent.keys.iter().map(|k| k.to_bytes().unwrap()).collect())
}

fn public(key: &PrivateKey) -> Vec<u8> {
    key.public_key().to_bytes().unwrap()
}

#[test]
fn ssh_auth_sock_comes_first_and_is_not_listed_twice() {
    let dir = Path::new("/run/user/1000");
    let gcr = dir.join("gcr/ssh");
    let identities = Identities::at(Some(&gcr), Some(dir), Some(Path::new("/home/u/.ssh")));
    let expected = [
        "gcr/ssh",
        "ssh-agent.socket",
        "ssh-agent",
        "keyring/ssh",
        "gnupg/S.gpg-agent.ssh",
    ];
    assert_eq!(
        identities.agent_sockets,
        expected.map(|name| dir.join(name))
    );
    let files = [
        "id_ed25519",
        "id_ecdsa",
        "id_rsa",
        "id_mldsa44_ed25519",
        "id_mldsa87_p384",
    ];
    assert_eq!(
        identities.key_files(),
        files.map(|name| Path::new("/home/u/.ssh").join(name))
    );
}

#[tokio::test]
async fn ssh_auth_sock_wins_over_a_well_known_socket() {
    let dir = tempfile::tempdir().unwrap();
    let (mine, other) = (random_key(), random_key());
    let sock = dir.path().join("mine");
    serve_agent(&sock, vec![mine.clone()]);
    serve_agent(&dir.path().join("gcr/ssh"), vec![other]);
    let identities = Identities::at(Some(&sock), Some(dir.path()), None);
    assert_eq!(found(&identities).await.unwrap(), [public(&mine)]);
}

/// A missing, stale, non-socket or empty `SSH_AUTH_SOCK` falls back to
/// the next agent that holds a key, past ones that do not.
#[tokio::test]
async fn an_unusable_ssh_auth_sock_falls_back_to_a_well_known_socket() {
    let dir = tempfile::tempdir().unwrap();
    let key = random_key();
    let stale = dir.path().join("ssh-agent.socket");
    drop(std::os::unix::net::UnixListener::bind(&stale).unwrap());
    let file = dir.path().join("ssh-agent");
    std::fs::write(&file, "not a socket").unwrap();
    let empty = dir.path().join("gcr/ssh");
    serve_agent(&empty, vec![]);
    serve_agent(&dir.path().join("keyring/ssh"), vec![key.clone()]);

    let missing = dir.path().join("missing");
    for sock in [
        None,
        Some(&missing),
        Some(&stale),
        Some(&file),
        Some(&empty),
    ] {
        let identities = Identities::at(sock.map(PathBuf::as_path), Some(dir.path()), None);
        assert_eq!(
            found(&identities).await.unwrap(),
            [public(&key)],
            "SSH_AUTH_SOCK = {sock:?}"
        );
    }
}

#[tokio::test]
async fn a_socket_must_belong_to_the_user() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent");
    serve_agent(&path, vec![random_key()]);
    let owner = std::fs::metadata(&path).unwrap().uid();
    assert!(is_socket_of(&path, owner));
    assert!(!is_socket_of(&path, owner + 1));

    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(is_socket_of(&link, owner), "tmux setups link to the socket");
}

#[tokio::test]
async fn no_agent_and_an_empty_agent_are_told_apart() {
    let dir = tempfile::tempdir().unwrap();
    let identities = Identities::at(None, Some(dir.path()), None);
    assert!(
        found(&identities)
            .await
            .unwrap_err()
            .contains("no SSH agent found")
    );
    assert!(
        found(&Identities::default())
            .await
            .unwrap_err()
            .contains("no SSH agent found")
    );
    serve_agent(&dir.path().join("gcr/ssh"), vec![]);
    assert!(found(&identities).await.unwrap_err().contains("no keys"));
}

/// Paused time: the clock jumps to the timeout while the socket is idle.
#[tokio::test(start_paused = true)]
async fn an_agent_that_never_answers_is_given_up_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("silent");
    let _listener = UnixListener::bind(&path).unwrap();
    let error = found(&Identities::at(Some(&path), None, None)).await;
    assert!(error.unwrap_err().contains("no SSH agent found"));
}
