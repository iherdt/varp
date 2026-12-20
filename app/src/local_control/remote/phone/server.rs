//! The SSH server itself (russh). Public keys only; a session channel of a
//! paired phone is joined to the bridge socket, a phone that is not paired
//! may only ask to be.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use russh::keys::PrivateKey;
use russh::server::{Auth, ChannelOpenHandle, Msg, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId, MethodKind, MethodSet};
use tokio::io::AsyncWriteExt as _;

use super::store;

pub async fn run(key: PrivateKey, folder: PathBuf, bridge_socket: PathBuf) {
    let host_blob = store::blob(key.public_key());
    let config = config(key);
    let listener = match tokio::net::TcpListener::bind(("0.0.0.0", super::PORT)).await {
        Ok(listener) => listener,
        Err(error) => {
            let error = format!("port {} is taken: {error}", super::PORT);
            log::warn!("phone server did not start: {error}");
            super::set_listening(Err(error));
            return;
        }
    };
    super::set_listening(Ok(super::PORT));
    super::bonjour::announce(super::PORT, &super::mac_name(), &super::addresses());
    log::info!("phone server listening on port {}", super::PORT);
    serve(config, host_blob, folder, bridge_socket, listener).await;
}

fn config(key: PrivateKey) -> Arc<russh::server::Config> {
    Arc::new(russh::server::Config {
        methods: MethodSet::from(&[MethodKind::PublicKey][..]),
        auth_rejection_time: Duration::from_secs(1),
        auth_rejection_time_initial: Some(Duration::ZERO),
        inactivity_timeout: None,
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 4,
        nodelay: true,
        keys: vec![key],
        ..Default::default()
    })
}

async fn serve(
    config: Arc<russh::server::Config>,
    host_blob: Vec<u8>,
    folder: PathBuf,
    bridge_socket: PathBuf,
    listener: tokio::net::TcpListener,
) {
    let mut server = Server {
        folder,
        bridge_socket,
        host_blob,
    };
    if let Err(error) = russh::server::Server::run_on_socket(&mut server, config, &listener).await {
        log::warn!("phone server stopped: {error}");
        super::set_listening(Err(error.to_string()));
    }
}

#[derive(Clone)]
struct Server {
    folder: PathBuf,
    bridge_socket: PathBuf,
    host_blob: Vec<u8>,
}

impl russh::server::Server for Server {
    type Handler = Client;

    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Client {
        Client {
            server: self.clone(),
            phone: None,
            paired: false,
            channels: HashMap::new(),
        }
    }
}

struct Client {
    server: Server,
    /// The key the phone signed in with: its OpenSSH line and blob.
    phone: Option<(String, Vec<u8>)>,
    /// Signed in with a paired key, not only to pair.
    paired: bool,
    channels: HashMap<ChannelId, Channel<Msg>>,
}

impl russh::server::Handler for Client {
    type Error = russh::Error;

    async fn auth_publickey(&mut self, _user: &str, key: VerifiedPublicKey<'_>) -> Result<Auth, Self::Error> {
        let line = store::line(key.public_key);
        let paired = store::phones(&self.server.folder)
            .iter()
            .any(|phone| phone.key == line);
        // A phone that is not paired gets in, but may only ask to pair
        // (`start`): with the code while pairing is open, or as a phone that
        // found the Mac nearby, which the person must still let in.
        self.paired = paired;
        self.phone = Some((line, store::blob(key.public_key)));
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.paired
            && let Some((key, _)) = &self.phone
        {
            super::add_live(key.clone(), session.handle());
            store::seen(&self.server.folder, key);
        }
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(&mut self, id: ChannelId, data: &[u8], session: &mut Session) -> Result<(), Self::Error> {
        let command = String::from_utf8_lossy(data).into_owned();
        self.start(id, Some(command), session)
    }

    async fn shell_request(&mut self, id: ChannelId, session: &mut Session) -> Result<(), Self::Error> {
        self.start(id, None, session)
    }
}

impl Client {
    fn start(&mut self, id: ChannelId, command: Option<String>, session: &mut Session) -> Result<(), russh::Error> {
        let (Some(channel), Some((key, blob))) = (self.channels.remove(&id), self.phone.clone()) else {
            return session.channel_failure(id);
        };
        let pairing = command
            .as_deref()
            .is_some_and(|command| command.starts_with("pair ") || command.starts_with("pair-nearby") || command.starts_with("pair-code "));
        if pairing {
            session.channel_success(id)?;
            let host_blob = self.server.host_blob.clone();
            let command = command.unwrap_or_default();
            tokio::spawn(async move {
                let answer = super::pair(&command, key, blob, host_blob).await;
                log::info!("pairing: answering the phone: {answer}");
                let mut stream = channel.into_stream();
                let written = stream.write_all(format!("{answer}\n").as_bytes()).await;
                let ended = stream.shutdown().await;
                log::info!("pairing: answer written: {written:?}, channel ended: {ended:?}");
            });
            return Ok(());
        }
        if command.as_deref() == Some("check") {
            // The phone asks whether it is still paired: so it can say so when
            // the phone was removed here.
            session.channel_success(id)?;
            let paired = self.paired;
            tokio::spawn(async move {
                let mut stream = channel.into_stream();
                let answer = if paired {
                    serde_json::json!({ "ok": true, "mac": super::mac_name(), "pairing": super::pairing_open() })
                } else {
                    serde_json::json!({ "ok": false, "error": "unpaired", "pairing": super::pairing_open() })
                };
                let _ = stream.write_all(format!("{answer}\n").as_bytes()).await;
                let _ = stream.shutdown().await;
            });
            return Ok(());
        }
        if !self.paired {
            return session.channel_failure(id);
        }
        if command.as_deref() == Some("unpair") {
            // The phone forgot this Mac: the Mac forgets the phone.
            session.channel_success(id)?;
            tokio::spawn(async move {
                let mut stream = channel.into_stream();
                let _ = stream.write_all(b"{\"ok\":true}\n").await;
                let _ = stream.shutdown().await;
                if let Err(error) = super::remove_phone(&key) {
                    log::warn!("a phone that unpaired itself was not removed: {error}");
                }
            });
            return Ok(());
        }
        // Whatever the command, a paired phone gets the bridge: what
        // `nc -U <socket>` gave it behind Remote Login.
        session.channel_success(id)?;
        let socket = self.server.bridge_socket.clone();
        tokio::spawn(async move {
            let mut stream = channel.into_stream();
            match tokio::net::UnixStream::connect(&socket).await {
                Ok(mut bridge) => {
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut bridge).await;
                }
                Err(error) => log::warn!("phone server: bridge not reached: {error}"),
            }
            let _ = stream.shutdown().await;
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use russh::ChannelMsg;
    use russh::keys::ssh_key::private::Ed25519Keypair;
    use russh::keys::{PrivateKey, PrivateKeyWithHashAlg};

    use super::*;

    struct TrustAny;

    impl russh::client::Handler for TrustAny {
        type Error = russh::Error;

        async fn check_server_key(&mut self, _: &russh::keys::PublicKeyOrCertificate) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    /// A phone with the code asks to pair, the person clicks the right code: the phone
    /// hears that it was let in, and the channel ends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn the_phone_hears_the_answer() {
        let dir = tempfile::tempdir().expect("temp folder");
        let folder = dir.path().to_path_buf();
        let _ = store::TEST_FOLDER.set(folder.clone());
        let key = store::host_key(&folder).expect("host key");
        let host_blob = store::blob(key.public_key());
        let config = config(key);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("address").port();
        tokio::spawn(serve(config, host_blob, folder.clone(), folder.join("none.sock"), listener));

        let invite = super::super::open_pairing().expect("pairing opens");
        let phone = Arc::new(PrivateKey::from(Ed25519Keypair::from_seed(&[9; 32])));
        let mut session = russh::client::connect(Arc::new(russh::client::Config::default()), ("127.0.0.1", port), TrustAny)
            .await
            .expect("connects");
        let auth = session
            .authenticate_publickey("varp", PrivateKeyWithHashAlg::new(phone, None))
            .await
            .expect("signs in");
        assert!(auth.success(), "a phone with an open invite gets in");
        let mut channel = session.channel_open_session().await.expect("session");
        let token: String = invite.token.iter().map(|byte| format!("{byte:02x}")).collect();
        channel.exec(true, format!("pair {token} VGVzdA")).await.expect("exec");

        // The person at the Mac clicks the code the phone shows.
        tokio::spawn(async {
            loop {
                let code = super::super::state().request.as_ref().map(|request| request.code.clone());
                if let Some(code) = code {
                    super::super::pick(&code);
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });

        let mut heard = String::new();
        let mut ended = false;
        let wait = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(message) = channel.wait().await {
                match message {
                    ChannelMsg::Data { data } => heard.push_str(&String::from_utf8_lossy(&data)),
                    ChannelMsg::Eof | ChannelMsg::Close => {
                        ended = true;
                        if heard.ends_with('\n') {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        })
        .await;
        assert!(wait.is_ok(), "no answer within 10 s; heard {heard:?}, ended {ended}");
        assert!(heard.contains("\"ok\":true"), "heard {heard:?}");
        assert_eq!(store::phones(&folder).len(), 1);

        // Signed in again, the paired phone can ask whether it is paired.
        let phone = Arc::new(PrivateKey::from(Ed25519Keypair::from_seed(&[9; 32])));
        let mut session = russh::client::connect(Arc::new(russh::client::Config::default()), ("127.0.0.1", port), TrustAny)
            .await
            .expect("connects again");
        let auth = session
            .authenticate_publickey("varp", PrivateKeyWithHashAlg::new(phone, None))
            .await
            .expect("signs in again");
        assert!(auth.success());
        let mut channel = session.channel_open_session().await.expect("session");
        channel.exec(true, "check").await.expect("exec");
        let mut heard = String::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(message) = channel.wait().await {
                match message {
                    ChannelMsg::Data { data } => heard.push_str(&String::from_utf8_lossy(&data)),
                    ChannelMsg::Eof | ChannelMsg::Close => break,
                    _ => {}
                }
            }
        })
        .await;
        assert!(heard.contains("\"ok\":true"), "check heard {heard:?}");

        // With pairing closed, another phone that found the Mac nearby gets in
        // and asks; it is let in when the person clicks its code.
        assert!(super::super::snapshot().invite.is_none(), "pairing is closed");
        let other = Arc::new(PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32])));
        let mut session = russh::client::connect(Arc::new(russh::client::Config::default()), ("127.0.0.1", port), TrustAny)
            .await
            .expect("connects");
        let auth = session
            .authenticate_publickey("varp", PrivateKeyWithHashAlg::new(other, None))
            .await
            .expect("signs in");
        assert!(auth.success(), "an unpaired phone gets in to ask");
        // Asked, the Mac says it is not paired; the bridge stays shut.
        let mut channel = session.channel_open_session().await.expect("session");
        channel.exec(true, "check").await.expect("exec");
        let mut heard = String::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(message) = channel.wait().await {
                match message {
                    ChannelMsg::Data { data } => heard.push_str(&String::from_utf8_lossy(&data)),
                    ChannelMsg::Eof | ChannelMsg::Close => break,
                    _ => {}
                }
            }
        })
        .await;
        assert!(heard.contains("\"error\":\"unpaired\""), "unpaired check heard {heard:?}");
        let mut channel = session.channel_open_session().await.expect("session");
        assert!(channel.exec(true, "bridge").await.is_ok());
        let refused = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(message) = channel.wait().await {
                match message {
                    ChannelMsg::Failure => return true,
                    ChannelMsg::Data { .. } => return false,
                    _ => {}
                }
            }
            true
        })
        .await;
        assert_eq!(refused, Ok(true), "an unpaired phone reached the bridge");
        let mut channel = session.channel_open_session().await.expect("session");
        channel.exec(true, "pair-nearby aVBob25l").await.expect("exec");
        tokio::spawn(async {
            loop {
                let code = super::super::state().request.as_ref().map(|request| request.code.clone());
                if let Some(code) = code {
                    super::super::pick(&code);
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let mut heard = String::new();
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(message) = channel.wait().await {
                match message {
                    ChannelMsg::Data { data } => heard.push_str(&String::from_utf8_lossy(&data)),
                    ChannelMsg::Eof | ChannelMsg::Close => break,
                    _ => {}
                }
            }
        })
        .await;
        assert!(heard.contains("\"ok\":true"), "nearby heard {heard:?}");
        assert_eq!(store::phones(&folder).len(), 2);

        // The short code: wrong digits are counted and the fifth closes
        // pairing; the right ones pair, with the click on the Mac as always.
        let host_blob = store::blob(store::host_key(&folder).expect("host key").public_key());
        super::super::open_pairing().expect("pairing opens");
        let digits = super::super::snapshot().typed.expect("a short code while pairing is open");
        assert_eq!(digits.len(), 6);
        let wrong = if digits == "000000" { "111111" } else { "000000" };
        for _ in 0..4 {
            let answer = super::super::pair(&format!("pair-code {wrong} VGVzdA"), "k".into(), vec![1], host_blob.clone()).await;
            assert!(answer.contains("\"code\""), "wrong code answered {answer}");
        }
        let answer = super::super::pair(&format!("pair-code {wrong} VGVzdA"), "k".into(), vec![1], host_blob.clone()).await;
        assert!(answer.contains("\"closed\""), "fifth wrong code answered {answer}");
        assert!(super::super::snapshot().invite.is_none(), "five wrong codes close pairing");
        super::super::open_pairing().expect("pairing opens again");
        let digits = super::super::snapshot().typed.expect("a new short code");
        tokio::spawn(async {
            loop {
                let code = super::super::state().request.as_ref().map(|request| request.code.clone());
                if let Some(code) = code {
                    super::super::pick(&code);
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let answer = super::super::pair(
            &format!("pair-code {digits} VGVzdA"),
            "ssh-ed25519 AAAATYPED".into(),
            vec![2],
            host_blob.clone(),
        )
        .await;
        assert!(answer.contains("\"ok\":true"), "typed code answered {answer}");
        assert_eq!(store::phones(&folder).len(), 3);
        assert!(super::super::snapshot().invite.is_none(), "the code is used up");
    }

    /// For the phone's own test (VarpTests `PairingServerTests`): a server on port 18278 with a
    /// throwaway host key, its pairing text written to the file in VARP_PAIR_INVITE_FILE; the
    /// right code is clicked as soon as a phone asks. Runs for 90 s.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[ignore]
    async fn a_server_for_the_phone_test() {
        let Ok(file) = std::env::var("VARP_PAIR_INVITE_FILE") else {
            return;
        };
        let dir = tempfile::tempdir().expect("temp folder");
        let folder = dir.path().to_path_buf();
        let _ = store::TEST_FOLDER.set(folder.clone());
        let key = store::host_key(&folder).expect("host key");
        let host_blob = store::blob(key.public_key());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:18278").await.expect("bind");
        tokio::spawn(serve(config(key), host_blob, folder.clone(), folder.join("none.sock"), listener));
        let invite = super::super::open_pairing().expect("pairing opens");
        // The short code next to it, for the phone's typed-code test.
        let typed = super::super::snapshot().typed.expect("a short code");
        std::fs::write(format!("{file}.typed"), &typed).expect("short code written");
        std::fs::write(&file, invite.text()).expect("invite written");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
        let mut picked = false;
        while tokio::time::Instant::now() < deadline {
            let code = super::super::state().request.as_ref().map(|request| request.code.clone());
            if let Some(code) = code.filter(|_| !picked) {
                // As a person would: a moment later.
                tokio::time::sleep(Duration::from_secs(2)).await;
                super::super::pick(&code);
                picked = true;
                eprintln!("picked {code}");
            }
            if picked && !store::phones(&folder).is_empty() {
                eprintln!("phone kept: {}", store::phones(&folder)[0].key);
                tokio::time::sleep(Duration::from_secs(15)).await;
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("no phone paired in 90 s");
    }
}
