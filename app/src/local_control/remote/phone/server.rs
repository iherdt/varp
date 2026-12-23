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

/// Connections that have not signed in yet: more are not taken. Anyone who reaches the port
/// can open them, and each holds a file handle of the app.
const MOST_WAITING: usize = 48;
/// Of those, from one address.
const MOST_WAITING_FROM_ONE: usize = 12;
/// How long a connection has to sign in. A phone needs well under a second.
const SIGN_IN_WAIT: Duration = Duration::from_secs(20);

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
    let waiting: Arc<std::sync::Mutex<Waiting>> = Arc::default();
    // Gone with this task, which is how Remote Control is turned off: every connection
    // hears that and ends, also one that has not said a word yet.
    let (closing, _) = tokio::sync::broadcast::channel::<()>(1);
    let mut refused = false;
    loop {
        let (socket, peer) = match listener.accept().await {
            Ok(accepted) => {
                refused = false;
                accepted
            }
            Err(error) => {
                // Out of file handles, for one. Said once and tried again: the phones are
                // not left outside until someone turns Remote Control off and on.
                if !refused {
                    log::warn!("phone server: a connection was not taken: {error}");
                }
                refused = true;
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
        };
        let Some(place) = Place::take(&waiting, peer.ip()) else {
            log::debug!("phone server: too many connections that have not signed in; one dropped");
            continue;
        };
        let mut handler = russh::server::Server::new_client(&mut server, Some(peer));
        handler.place = Some(place);
        let signed_in = handler.signed_in.clone();
        let config = config.clone();
        let mut closing = closing.subscribe();
        tokio::spawn(async move {
            let _ = socket.set_nodelay(true);
            let deadline = tokio::time::Instant::now() + SIGN_IN_WAIT;
            let started = tokio::select! {
                _ = closing.recv() => return,
                started = tokio::time::timeout_at(
                    deadline,
                    russh::server::run_stream(config, socket, handler),
                ) => started,
            };
            // One that never said who it is, or not as SSH: dropped with its socket.
            let Ok(Ok(session)) = started else {
                return;
            };
            let handle = session.handle();
            tokio::pin!(session);
            let mut asked = false;
            let why = loop {
                tokio::select! {
                    _ = &mut session => return,
                    _ = closing.recv() => break "Remote Control was turned off",
                    _ = tokio::time::sleep_until(deadline), if !asked => {
                        asked = true;
                        if !signed_in.load(Ordering::Relaxed) {
                            break "not signed in";
                        }
                    }
                }
            };
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, why.into(), "en".into())
                .await;
            let _ = tokio::time::timeout(Duration::from_secs(5), &mut session).await;
        });
    }
}

/// How many connections have not signed in yet, in all and by address.
#[derive(Default)]
struct Waiting {
    all: usize,
    from: HashMap<std::net::IpAddr, usize>,
}

/// One connection's place among those: given back when it signs in or ends.
struct Place {
    waiting: Arc<std::sync::Mutex<Waiting>>,
    peer: std::net::IpAddr,
}

impl Place {
    fn take(waiting: &Arc<std::sync::Mutex<Waiting>>, peer: std::net::IpAddr) -> Option<Self> {
        let mut counts = waiting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if counts.all >= MOST_WAITING
            || counts.from.get(&peer).copied().unwrap_or(0) >= MOST_WAITING_FROM_ONE
        {
            return None;
        }
        counts.all += 1;
        *counts.from.entry(peer).or_default() += 1;
        Some(Self {
            waiting: waiting.clone(),
            peer,
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut counts = self
            .waiting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        counts.all = counts.all.saturating_sub(1);
        if let Some(count) = counts.from.get_mut(&self.peer) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.from.remove(&self.peer);
            }
        }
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
            place: None,
            signed_in: Arc::default(),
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
    /// Its place among the connections that have not signed in; none once it has.
    place: Option<Place>,
    /// Whether it signed in: asked when its time for that is up.
    signed_in: Arc<std::sync::atomic::AtomicBool>,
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
        self.signed_in.store(true, Ordering::Relaxed);
        self.place = None;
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
                let mut stream = channel.into_stream();
                let answer = super::pair(&command, key, blob, host_blob, peer, &mut stream).await;
                log::info!("pairing: answering the phone: {answer}");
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

    use super::super::invite;

    /// A phone that found the Mac itself asks with `command`: it promises a value, hears
    /// the Mac's and says its own. The Mac's answer, and the digits the phone would show
    /// (none when the Mac refused before it said its value). `honest` false: it says another
    /// value than it promised.
    async fn asks_as(
        command: &str,
        key: String,
        blob: Vec<u8>,
        host_blob: Vec<u8>,
        peer: Option<std::net::IpAddr>,
        honest: bool,
    ) -> (String, Option<String>) {
        use tokio::io::AsyncBufReadExt as _;
        let mine = [5u8; 16];
        let promised = invite::hex(&invite::commitment(&blob, &mine));
        let command = format!("{command} {promised}");
        let (ours, mut theirs) = tokio::io::duplex(1024);
        let (phone_blob, host) = (blob.clone(), host_blob.clone());
        let mac = tokio::spawn(async move {
            super::super::pair(&command, key, blob, host_blob, peer, &mut theirs).await
        });
        let (read, mut write) = tokio::io::split(ours);
        let mut line = String::new();
        let _ = tokio::io::BufReader::new(read).read_line(&mut line).await;
        let said = serde_json::from_str::<serde_json::Value>(&line).ok();
        let theirs = said.and_then(|said| invite::unhex::<16>(said["nonce"].as_str()?));
        let mut code = None;
        if let Some(theirs) = theirs {
            code = Some(invite::matched_code(&host, &phone_blob, &mine, &theirs));
            let told = if honest { mine } else { [6u8; 16] };
            write
                .write_all(format!("{}\n", invite::hex(&told)).as_bytes())
                .await
                .expect("the phone's value");
        }
        (mac.await.expect("pairing ran"), code)
    }

    async fn asks(
        command: &str,
        key: String,
        blob: Vec<u8>,
        host_blob: Vec<u8>,
        peer: Option<std::net::IpAddr>,
    ) -> (String, Option<String>) {
        asks_as(command, key, blob, host_blob, peer, true).await
    }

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
        // A phone from before the promise is told to update, and nothing is asked of the person.
        let mut channel = session.channel_open_session().await.expect("session");
        channel
            .exec(true, "pair-nearby aVBob25l")
            .await
            .expect("exec");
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
            heard.contains("update Varp on the phone"),
            "an old phone heard {heard:?}"
        );
        assert!(super::super::state().request.is_none());

        // One of today promises a value, hears the Mac's, says its own; then both show
        // the same digits and the person clicks them.
        let host_blob = store::blob(store::host_key(&folder).expect("host key").public_key());
        let phone_blob = store::blob(other().public_key());
        let mine = [5u8; 16];
        let promised = invite::hex(&invite::commitment(&phone_blob, &mine));
        let mut channel = session.channel_open_session().await.expect("session");
        channel
            .exec(true, format!("pair-nearby aVBob25l {promised}"))
            .await
            .expect("exec");
        let mut heard = String::new();
        let mut shown = None;
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(message) = channel.wait().await {
                match message {
                    ChannelMsg::Data { data } => {
                        heard.push_str(&String::from_utf8_lossy(&data));
                        if shown.is_none()
                            && let Some((line, _)) = heard.split_once('\n')
                        {
                            let said: serde_json::Value =
                                serde_json::from_str(line).expect("the Mac's value");
                            let theirs =
                                invite::unhex::<16>(said["nonce"].as_str().expect("nonce"))
                                    .expect("sixteen bytes");
                            let code =
                                invite::matched_code(&host_blob, &phone_blob, &mine, &theirs);
                            assert!(
                                super::super::state().request.is_none(),
                                "nothing is shown before the phone said its value"
                            );
                            channel
                                .data(format!("{}\n", invite::hex(&mine)).as_bytes())
                                .await
                                .expect("the phone's value");
                            // The person at the Mac clicks what the phone shows.
                            let code_to_click = code.clone();
                            tokio::spawn(async move {
                                loop {
                                    let round = super::super::state()
                                        .request
                                        .as_ref()
                                        .map(|request| request.round);
                                    if let Some(round) = round {
                                        super::super::pick(round, &code_to_click);
                                        return;
                                    }
                                    tokio::time::sleep(Duration::from_millis(20)).await;
                                }
                            });
                            shown = Some(code);
                        }
                    }
                    ChannelMsg::Eof | ChannelMsg::Close => break,
                    _ => {}
                }
            }
        })
        .await;
        assert!(shown.is_some(), "the Mac said its value: {heard:?}");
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
            let answer = asks(
                &format!("pair-code {wrong} VGVzdA"),
                "k".into(),
                vec![1],
                host_blob.clone(),
                from(1),
            )
            .await
            .0;
            assert!(answer.contains("\"code\""), "wrong code answered {answer}");
        }
        let answer = asks(
            &format!("pair-code {digits} VGVzdA"),
            "k".into(),
            vec![1],
            host_blob.clone(),
            from(1),
        )
        .await
        .0;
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
                let answer = asks(
                    &format!("pair-code {wrong} VGVzdA"),
                    "k".into(),
                    vec![1],
                    host_blob.clone(),
                    from(last),
                )
                .await
                .0;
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
        let answer = asks(
            &format!("pair-code {digits} VGVzdA"),
            "ssh-ed25519 AAAATYPED".into(),
            vec![2],
            host_blob.clone(),
            None,
        )
        .await
        .0;
        assert!(
            answer.contains("\"ok\":true"),
            "typed code answered {answer}"
        );
        assert_eq!(store::phones(&folder).len(), 3);
        assert!(
            super::super::snapshot().invite.is_none(),
            "the code is used up"
        );

        // Both sides come to the same digits, and only after the phone said its value.
        super::super::open_pairing().expect("pairing opens");
        let digits = super::super::snapshot().typed.expect("a short code");
        let seen = Arc::new(std::sync::Mutex::new(None));
        let seen_by_person = seen.clone();
        tokio::spawn(async move {
            loop {
                let request = super::super::state()
                    .request
                    .as_ref()
                    .map(|request| (request.round, request.code.clone()));
                if let Some((round, code)) = request {
                    *seen_by_person.lock().expect("lock") = Some(code.clone());
                    super::super::pick(round, &code);
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let (answer, shown) = asks(
            &format!("pair-code {digits} RkVSTg"),
            "ssh-ed25519 AAAAFERN".into(),
            vec![4],
            host_blob.clone(),
            None,
        )
        .await;
        assert!(
            answer.contains("\"ok\":true"),
            "an honest phone heard {answer}"
        );
        assert_eq!(
            shown,
            seen.lock().expect("lock").clone(),
            "both screens show the same"
        );
        assert_eq!(store::phones(&folder).len(), 4);

        // A phone that says another value than it promised gets nowhere: nothing is put to
        // the person. After a few that asked and left, only the QR code is still taken.
        let invite = super::super::open_pairing().expect("pairing opens");
        let digits = super::super::snapshot().typed.expect("a short code");
        for _ in 0..super::super::MOST_EXCHANGES {
            let (answer, shown) = asks_as(
                &format!("pair-code {digits} UElORQ"),
                "ssh-ed25519 AAAAPINE".into(),
                vec![5],
                host_blob.clone(),
                None,
                false,
            )
            .await;
            assert!(
                answer.contains("\"late\""),
                "a broken promise heard {answer}"
            );
            assert!(shown.is_some(), "it was told the Mac's value");
            assert!(super::super::state().request.is_none());
        }
        let (answer, shown) = asks(
            &format!("pair-code {digits} UElORQ"),
            "ssh-ed25519 AAAAPINE".into(),
            vec![5],
            host_blob.clone(),
            None,
        )
        .await;
        assert!(answer.contains("\"closed\""), "one too many heard {answer}");
        assert_eq!(shown, None, "and was not told another value");
        assert!(
            super::super::snapshot().invite.is_some(),
            "pairing stays open"
        );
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
        let token = invite::hex(&invite.token);
        let answer = super::super::pair(
            &format!("pair {token} TUFQTEU"),
            "ssh-ed25519 AAAAMAPLE".into(),
            vec![6],
            host_blob.clone(),
            None,
            &mut tokio::io::duplex(8).0,
        )
        .await;
        assert!(answer.contains("\"ok\":true"), "the QR code heard {answer}");
        assert_eq!(store::phones(&folder).len(), 5);

        // From outside this Mac's networks, a phone nearby is not heard, pairing open or not.
        super::super::open_pairing().expect("pairing opens");
        let answer = asks(
            "pair-nearby aVBob25l",
            "ssh-ed25519 AAAAFAR".into(),
            vec![3],
            host_blob.clone(),
            Some("203.0.113.9".parse().expect("an address")),
        )
        .await
        .0;
        assert!(
            answer.contains("\"closed\""),
            "a far phone nearby answered {answer}"
        );
        super::super::close_pairing();
    }

    /// Whoever reaches the port can open connections and say nothing. Only so many of them
    /// are held at once, so they cannot use up the app's file handles; the places come back
    /// when they end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn only_so_many_wait_to_sign_in() {
        use tokio::io::AsyncReadExt as _;
        let dir = tempfile::tempdir().expect("temp folder");
        let folder = dir.path().to_path_buf();
        let key = store::host_key(&folder).expect("host key");
        let host_blob = store::blob(key.public_key());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("address").port();
        tokio::spawn(serve(config(key), host_blob, folder, None, listener));
        // Whether the server began to speak SSH to a new connection, and the connection.
        let greeted = || async {
            let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("connects");
            let mut start = [0u8; 4];
            let read =
                tokio::time::timeout(Duration::from_secs(5), socket.read_exact(&mut start)).await;
            (matches!(read, Ok(Ok(_))) && &start == b"SSH-", socket)
        };
        let mut held = Vec::new();
        for _ in 0..MOST_WAITING_FROM_ONE {
            let (spoken_to, socket) = greeted().await;
            assert!(spoken_to, "a connection within the limit was not taken");
            held.push(socket);
        }
        let (spoken_to, _) = greeted().await;
        assert!(!spoken_to, "one more than may wait was taken");
        drop(held);
        let mut back = false;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if greeted().await.0 {
                back = true;
                break;
            }
        }
        assert!(back, "the places did not come back");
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
                // For the phone's test, which checks that it shows the same.
                std::fs::write(format!("{file}.picked"), &code).expect("the code written");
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
