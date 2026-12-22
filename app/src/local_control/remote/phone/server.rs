//! The SSH server itself (russh). Public keys only; a session channel of a
//! paired phone is joined to the bridge socket, a phone that is not paired
//! may only ask to be.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use russh::keys::PrivateKey;
use russh::server::{Auth, ChannelOpenHandle, Msg, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId, MethodKind, MethodSet};
use tokio::io::AsyncWriteExt as _;

use super::store;
use crate::local_control::remote::BridgeSpawner;

/// Phones that are not paired, signed in at once: more are turned away.
const MOST_UNPAIRED: usize = 16;
/// Of those, from one address: one phone retrying can never fill them all.
const MOST_UNPAIRED_FROM_ONE: usize = 4;

/// How long a phone that is not paired may stay connected: the three minutes of a code,
/// the minute the person has after it, and some.
const UNPAIRED_FOR: Duration = Duration::from_secs(5 * 60);

/// Channels one connection may have open but not yet used.
const MOST_CHANNELS: usize = 8;

pub async fn run(key: PrivateKey, folder: PathBuf, spawner: Option<BridgeSpawner>) {
    let host_blob = store::blob(key.public_key());
    let config = config(key);
    // Turned off and on again quickly, the server before may not have let go of the
    // port yet: tried for a few seconds.
    let mut tries = 0;
    let bound = loop {
        match tokio::net::TcpListener::bind(("0.0.0.0", super::PORT)).await {
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse && tries < 15 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            other => break other,
        }
    };
    let listener = match bound {
        Ok(listener) => listener,
        Err(error) => {
            let error = format!("port {} is taken: {error}", super::PORT);
            log::warn!("phone server did not start: {error}");
            super::set_listening(Err(error));
            return;
        }
    };
    super::set_listening(Ok(super::PORT));
    super::bonjour::announce(super::PORT, &super::mac_name(), &super::lan_addresses());
    log::info!("phone server listening on port {}", super::PORT);
    serve(config, host_blob, folder, spawner, listener).await;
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
    spawner: Option<BridgeSpawner>,
    listener: tokio::net::TcpListener,
) {
    let mut server = Server {
        folder,
        spawner,
        host_blob,
        unpaired: Arc::new(AtomicUsize::new(0)),
        unpaired_from: Arc::default(),
    };
    if let Err(error) = russh::server::Server::run_on_socket(&mut server, config, &listener).await {
        log::warn!("phone server stopped: {error}");
        super::set_listening(Err(error.to_string()));
    }
}

#[derive(Clone)]
struct Server {
    folder: PathBuf,
    /// Serves a paired phone's bridge; none in tests.
    spawner: Option<BridgeSpawner>,
    host_blob: Vec<u8>,
    /// Phones signed in that are not paired.
    unpaired: Arc<AtomicUsize>,
    /// The same, by address.
    unpaired_from: Arc<std::sync::Mutex<HashMap<std::net::IpAddr, usize>>>,
}

impl russh::server::Server for Server {
    type Handler = Client;

    fn new_client(&mut self, peer: Option<std::net::SocketAddr>) -> Client {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Client {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            server: self.clone(),
            peer: peer.map(|peer| peer.ip()),
            phone: None,
            counted: false,
            live: false,
            channels: HashMap::new(),
        }
    }
}

struct Client {
    id: u64,
    server: Server,
    peer: Option<std::net::IpAddr>,
    /// The key the phone signed in with: its OpenSSH line and blob.
    phone: Option<(String, Vec<u8>)>,
    /// Counted among the phones that are not paired.
    counted: bool,
    /// Listed among the connections, which turning Remote Control off ends.
    live: bool,
    channels: HashMap<ChannelId, Channel<Msg>>,
}

impl Client {
    /// Whether the key is paired now: asked again for every channel, so a phone removed
    /// while connected gets nothing more.
    fn paired(&self) -> bool {
        self.phone
            .as_ref()
            .is_some_and(|(key, _)| store::is_paired(&self.server.folder, key))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if self.counted {
            self.server.unpaired.fetch_sub(1, Ordering::Relaxed);
            if let Some(peer) = self.peer {
                let mut from = self
                    .server
                    .unpaired_from
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(count) = from.get_mut(&peer) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        from.remove(&peer);
                    }
                }
            }
        }
        if self.live {
            super::drop_live(self.id);
        }
    }
}

impl russh::server::Handler for Client {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        _user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        let line = store::line(key.public_key);
        let paired = store::is_paired(&self.server.folder, &line);
        // A phone that is not paired gets in only while pairing is open (or its request
        // waits for the click), and then may only ask to pair and ask whether it is paired.
        // Otherwise it is turned away at once: a phone this Mac removed hears so straight
        // away ("the Mac does not know this phone") and stops trying. Only so many at once,
        // fewer from one address, each for a while.
        let reject = || Auth::Reject {
            proceed_with_methods: None,
            partial_success: false,
        };
        if !paired && !self.counted {
            if !super::takes_unpaired() {
                log::debug!(
                    "phone server: a phone that is not paired, with pairing closed, turned away"
                );
                return Ok(reject());
            }
            if let Some(peer) = self.peer {
                let mut from = self
                    .server
                    .unpaired_from
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let count = from.entry(peer).or_default();
                if *count >= MOST_UNPAIRED_FROM_ONE {
                    log::info!(
                        "phone server: too many unpaired connections from one address; one turned away"
                    );
                    return Ok(reject());
                }
                *count += 1;
            }
            self.counted = true;
            if self.server.unpaired.fetch_add(1, Ordering::Relaxed) >= MOST_UNPAIRED {
                log::info!("phone server: too many phones that are not paired; one turned away");
                // Counted, so the drop of this connection gives both counts back.
                return Ok(reject());
            }
        }
        self.phone = Some((line, store::blob(key.public_key)));
        Ok(Auth::Accept)
    }

    /// Signed in: the connection is listed (so removing its phone, or turning Remote
    /// Control off, ends it), and one that is not paired is let go after a while, whether
    /// it opens a channel or not.
    async fn auth_succeeded(&mut self, session: &mut Session) -> Result<(), Self::Error> {
        let Some((key, _)) = &self.phone else {
            return Ok(());
        };
        if !self.live {
            super::add_live(self.id, key.clone(), session.handle());
            self.live = true;
        }
        if !store::is_paired(&self.server.folder, key) {
            let (handle, folder, key) = (session.handle(), self.server.folder.clone(), key.clone());
            tokio::spawn(async move {
                tokio::time::sleep(UNPAIRED_FOR).await;
                if !store::is_paired(&folder, &key) {
                    let _ = handle
                        .disconnect(
                            russh::Disconnect::ByApplication,
                            "not paired".into(),
                            "en".into(),
                        )
                        .await;
                }
            });
        }
        Ok(())
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let _ = session;
        if self.channels.len() >= MOST_CHANNELS {
            reply
                .reject(russh::ChannelOpenFailure::ResourceShortage)
                .await;
            return Ok(());
        }
        if self.paired()
            && let Some((key, _)) = &self.phone
        {
            store::seen(&self.server.folder, key);
        }
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        id: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let command = String::from_utf8_lossy(data).into_owned();
        self.start(id, Some(command), session)
    }

    async fn shell_request(
        &mut self,
        id: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.start(id, None, session)
    }
}

impl Client {
    fn start(
        &mut self,
        id: ChannelId,
        command: Option<String>,
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        let (Some(channel), Some((key, blob))) = (self.channels.remove(&id), self.phone.clone())
        else {
            return session.channel_failure(id);
        };
        let pairing = command.as_deref().is_some_and(|command| {
            command.starts_with("pair ")
                || command.starts_with("pair-nearby")
                || command.starts_with("pair-code ")
        });
        let paired = self.paired();
        if pairing {
            session.channel_success(id)?;
            let host_blob = self.server.host_blob.clone();
            let command = command.unwrap_or_default();
            let peer = self.peer;
            tokio::spawn(async move {
                let answer = super::pair(&command, key, blob, host_blob, peer).await;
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
            tokio::spawn(async move {
                let mut stream = channel.into_stream();
                let answer = if paired {
                    // Also where it can be reached now: a VPN may have been set up since it was paired.
                    serde_json::json!({
                        "ok": true,
                        "mac": super::mac_name(),
                        "pairing": super::pairing_open(),
                        "addresses": super::addresses(),
                    })
                } else {
                    serde_json::json!({ "ok": false, "error": "unpaired", "pairing": super::pairing_open() })
                };
                let _ = stream.write_all(format!("{answer}\n").as_bytes()).await;
                let _ = stream.shutdown().await;
            });
            return Ok(());
        }
        if !paired {
            // Anything else from a phone that is not paired: no, and the connection ends now
            // rather than holding a place for minutes.
            session.channel_failure(id)?;
            let handle = session.handle();
            tokio::spawn(async move {
                let _ = handle
                    .disconnect(
                        russh::Disconnect::ByApplication,
                        "not paired".into(),
                        "en".into(),
                    )
                    .await;
            });
            return Ok(());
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
        // `nc -U <socket>` gave it behind Remote Login, served here with the phone's key.
        let Some(spawner) = self.server.spawner.clone() else {
            return session.channel_failure(id);
        };
        session.channel_success(id)?;
        tokio::spawn(async move {
            let mut stream = channel.into_stream();
            match tokio::net::UnixStream::pair() {
                Ok((mut ours, theirs)) => {
                    tokio::spawn(crate::local_control::remote::serve_phone(
                        theirs, spawner, key,
                    ));
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut ours).await;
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

        async fn check_server_key(
            &mut self,
            _: &russh::keys::PublicKeyOrCertificate,
        ) -> Result<bool, Self::Error> {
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
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("address").port();
        tokio::spawn(serve(config, host_blob, folder.clone(), None, listener));

        let invite = super::super::open_pairing().expect("pairing opens");
        let phone = Arc::new(PrivateKey::from(Ed25519Keypair::from_seed(&[9; 32])));
        let mut session = russh::client::connect(
            Arc::new(russh::client::Config::default()),
            ("127.0.0.1", port),
            TrustAny,
        )
        .await
        .expect("connects");
        let auth = session
            .authenticate_publickey("varp", PrivateKeyWithHashAlg::new(phone, None))
            .await
            .expect("signs in");
        assert!(auth.success(), "a phone with an open invite gets in");
        let mut channel = session.channel_open_session().await.expect("session");
        let token: String = invite
            .token
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        channel
            .exec(true, format!("pair {token} VGVzdA"))
            .await
            .expect("exec");

        // The person at the Mac clicks the code the phone shows.
        tokio::spawn(async {
            loop {
                let request = super::super::state()
                    .request
                    .as_ref()
                    .map(|request| (request.round, request.code.clone()));
                if let Some((round, code)) = request {
                    super::super::pick(round, &code);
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
        assert!(
            wait.is_ok(),
            "no answer within 10 s; heard {heard:?}, ended {ended}"
        );
        assert!(heard.contains("\"ok\":true"), "heard {heard:?}");
        assert_eq!(store::phones(&folder).len(), 1);

        // Signed in again, the paired phone can ask whether it is paired.
        let phone = Arc::new(PrivateKey::from(Ed25519Keypair::from_seed(&[9; 32])));
        let mut session = russh::client::connect(
            Arc::new(russh::client::Config::default()),
            ("127.0.0.1", port),
            TrustAny,
        )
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
        assert!(
            heard.contains("\"addresses\":["),
            "a paired phone hears where the Mac is: {heard:?}"
        );

        // A phone this Mac does not know is turned away while pairing is closed: that is
        // how a removed phone hears at once that it was removed.
        assert!(
            super::super::snapshot().invite.is_none(),
            "pairing is closed"
        );
        let connect = || async {
            russh::client::connect(
                Arc::new(russh::client::Config::default()),
                ("127.0.0.1", port),
                TrustAny,
            )
            .await
            .expect("connects")
        };
        let other = || Arc::new(PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32])));
        let mut session = connect().await;
        let auth = session
            .authenticate_publickey("varp", PrivateKeyWithHashAlg::new(other(), None))
            .await
            .expect("answers");
        assert!(
            !auth.success(),
            "an unknown phone got in with pairing closed"
        );

        // With pairing open it gets in, but may only ask whether it is paired and ask to
        // pair; anything else ends its connection at once.
        super::super::open_pairing().expect("pairing opens");
        let mut session = connect().await;
        let auth = session
            .authenticate_publickey("varp", PrivateKeyWithHashAlg::new(other(), None))
            .await
            .expect("signs in");
        assert!(
            auth.success(),
            "an unpaired phone gets in to ask while pairing is open"
        );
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
        assert!(
            heard.contains("\"error\":\"unpaired\""),
            "unpaired check heard {heard:?}"
        );
        assert!(
            !heard.contains("addresses"),
            "only a paired phone hears where the Mac is"
        );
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
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            while !session.is_closed() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(
            ended.is_ok(),
            "the connection of an unpaired phone that asked for the bridge stayed open"
        );
        // The phone closes its end, as Varp for iPhone does when told; the place is free.
        drop(session);
        tokio::time::sleep(Duration::from_millis(300)).await;

        // From one address only a few unpaired connections at once.
        let mut held = Vec::new();
        let mut turned_away = false;
        for _ in 0..(MOST_UNPAIRED_FROM_ONE + 1) {
            let mut session = connect().await;
            let auth = session
                .authenticate_publickey("varp", PrivateKeyWithHashAlg::new(other(), None))
                .await
                .expect("answers");
            if auth.success() {
                held.push(session);
            } else {
                turned_away = true;
            }
        }
        // (The first phone's pairing connection above still counts: it signed in unpaired.)
        assert!(
            turned_away && (1..=MOST_UNPAIRED_FROM_ONE).contains(&held.len()),
            "held {}",
            held.len()
        );
        drop(held);
        tokio::time::sleep(Duration::from_millis(300)).await;

        let mut session = connect().await;
        let auth = session
            .authenticate_publickey("varp", PrivateKeyWithHashAlg::new(other(), None))
            .await
            .expect("signs in");
        assert!(auth.success(), "places come back when connections end");
        let mut channel = session.channel_open_session().await.expect("session");
        channel
            .exec(true, "pair-nearby aVBob25l")
            .await
            .expect("exec");
        tokio::spawn(async {
            loop {
                let request = super::super::state()
                    .request
                    .as_ref()
                    .map(|request| (request.round, request.code.clone()));
                if let Some((round, code)) = request {
                    super::super::pick(round, &code);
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
        let digits = super::super::snapshot()
            .typed
            .expect("a short code while pairing is open");
        assert_eq!(digits.len(), 6);
        let wrong = if digits == "000000" {
            "111111"
        } else {
            "000000"
        };
        let from = |last: u8| Some(std::net::IpAddr::from([10, 0, 0, last]));
        // One address: three wrong codes, then it is no longer heard; pairing stays open.
        for _ in 0..3 {
            let answer = super::super::pair(
                &format!("pair-code {wrong} VGVzdA"),
                "k".into(),
                vec![1],
                host_blob.clone(),
                from(1),
            )
            .await;
            assert!(answer.contains("\"code\""), "wrong code answered {answer}");
        }
        let answer = super::super::pair(
            &format!("pair-code {digits} VGVzdA"),
            "k".into(),
            vec![1],
            host_blob.clone(),
            from(1),
        )
        .await;
        assert!(
            answer.contains("\"closed\""),
            "a fourth try from one address answered {answer}"
        );
        assert!(
            super::super::snapshot().invite.is_some(),
            "one address does not close pairing"
        );
        // Ten wrong codes in all close it.
        for last in 2..=4 {
            for _ in 0..3 {
                let answer = super::super::pair(
                    &format!("pair-code {wrong} VGVzdA"),
                    "k".into(),
                    vec![1],
                    host_blob.clone(),
                    from(last),
                )
                .await;
                assert!(
                    answer.contains("\"code\"") || answer.contains("\"closed\""),
                    "wrong code answered {answer}"
                );
            }
        }
        assert!(
            super::super::snapshot().invite.is_none(),
            "ten wrong codes close pairing"
        );
        super::super::open_pairing().expect("pairing opens again");
        let digits = super::super::snapshot().typed.expect("a new short code");
        tokio::spawn(async {
            loop {
                let request = super::super::state()
                    .request
                    .as_ref()
                    .map(|request| (request.round, request.code.clone()));
                if let Some((round, code)) = request {
                    super::super::pick(round, &code);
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
            None,
        )
        .await;
        assert!(
            answer.contains("\"ok\":true"),
            "typed code answered {answer}"
        );
        assert_eq!(store::phones(&folder).len(), 3);
        assert!(
            super::super::snapshot().invite.is_none(),
            "the code is used up"
        );

        // From outside this Mac's networks, a phone nearby is not heard, pairing open or not.
        super::super::open_pairing().expect("pairing opens");
        let answer = super::super::pair(
            "pair-nearby aVBob25l",
            "ssh-ed25519 AAAAFAR".into(),
            vec![3],
            host_blob.clone(),
            Some("203.0.113.9".parse().expect("an address")),
        )
        .await;
        assert!(
            answer.contains("\"closed\""),
            "a far phone nearby answered {answer}"
        );
        super::super::close_pairing();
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
        let listener = tokio::net::TcpListener::bind("127.0.0.1:18278")
            .await
            .expect("bind");
        tokio::spawn(serve(
            config(key),
            host_blob,
            folder.clone(),
            None,
            listener,
        ));
        let invite = super::super::open_pairing().expect("pairing opens");
        // The short code next to it, for the phone's typed-code test.
        let typed = super::super::snapshot().typed.expect("a short code");
        std::fs::write(format!("{file}.typed"), &typed).expect("short code written");
        std::fs::write(&file, invite.text()).expect("invite written");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
        let mut picked = false;
        while tokio::time::Instant::now() < deadline {
            let request = super::super::state()
                .request
                .as_ref()
                .map(|request| (request.round, request.code.clone()));
            if let Some((round, code)) = request.filter(|_| !picked) {
                // As a person would: a moment later.
                tokio::time::sleep(Duration::from_secs(2)).await;
                super::super::pick(round, &code);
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
