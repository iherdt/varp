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
    let config = Arc::new(russh::server::Config {
        methods: MethodSet::from(&[MethodKind::PublicKey][..]),
        auth_rejection_time: Duration::from_secs(1),
        auth_rejection_time_initial: Some(Duration::ZERO),
        inactivity_timeout: None,
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 4,
        nodelay: true,
        keys: vec![key],
        ..Default::default()
    });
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
    log::info!("phone server listening on port {}", super::PORT);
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
        // A phone that is not paired gets in only while pairing is open, and
        // then may only pair.
        if !paired && super::snapshot().invite.is_none() {
            return Ok(Auth::reject());
        }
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
        let pairing = command.as_deref().is_some_and(|command| command.starts_with("pair "));
        if pairing {
            session.channel_success(id)?;
            let host_blob = self.server.host_blob.clone();
            let command = command.unwrap_or_default();
            tokio::spawn(async move {
                let answer = super::pair(&command, key, blob, host_blob).await;
                let mut stream = channel.into_stream();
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
