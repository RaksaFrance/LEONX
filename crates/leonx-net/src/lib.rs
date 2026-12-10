//! Transport réseau LEONX : QUIC sur UDP ([quinn]), chiffré en TLS 1.3.
//!
//! Une connexion porte :
//! - **un flux fiable et ordonné**, ouvert par le client : poignée de main,
//!   chat, événements, entités… (trames de `leonx-protocol`) ;
//! - **des datagrammes non fiables** pour ce qui est remplacé au tick suivant :
//!   positions (client → serveur) et snapshots (serveur → client). Un paquet
//!   perdu n'est pas renvoyé et ne retarde rien : c'est tout l'intérêt d'UDP
//!   pour un jeu, là où TCP bloque tout le flux en attendant le paquet perdu.
//!
//! **Identité du serveur.** Le serveur a un certificat auto-signé, conservé
//! dans un fichier. Il n'y a pas d'autorité de certification : le client
//! retient l'empreinte du certificat à la première connexion (comme SSH) et
//! refuse ensuite un serveur dont l'empreinte a changé ([`FingerprintChanged`]).
//! Le serveur prouve qu'il possède la clé à chaque connexion (signature TLS 1.3).
//!
//! **Liaison à la session.** [`channel_binding`] donne une valeur tirée des
//! clés de la session, la même des deux côtés. Le client la signe avec son
//! défi d'authentification : un intermédiaire ne peut pas relayer la signature.

use anyhow::{bail, Context};
use bytes::Bytes;
use leonx_protocol::{ClientMsg, EntityPos, PlayerState, ServerMsg};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{Connection, ConnectionError, Endpoint, IdleTimeout, TransportConfig, VarInt};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde::de::DeserializeOwned;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fmt;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use quinn;

/// Protocole annoncé dans TLS (ALPN). La version du protocole LEONX est
/// vérifiée ensuite par `Hello`, pour pouvoir expliquer un refus.
pub const ALPN: &[u8] = b"leonx";
/// Nom présenté dans TLS (le certificat est auto-signé, le nom est fixe).
const SERVER_NAME: &str = "leonx";
/// Sans aucun paquet pendant cette durée, la connexion est considérée perdue.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(15);
/// Le client envoie un paquet vide au moins à cet intervalle.
pub const KEEP_ALIVE: Duration = Duration::from_secs(4);
/// Délai maximal pour établir la connexion chiffrée.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const BINDING_LABEL: &[u8] = b"LEONX channel binding v1";
/// Place réservée dans un datagramme pour le numéro, le type de message, le
/// tick et les longueurs des listes d'un snapshot.
const SNAPSHOT_OVERHEAD: usize = 48;

/// Empreinte SHA-256 du certificat du serveur.
pub type Fingerprint = [u8; 32];

pub fn fingerprint_of(cert_der: &[u8]) -> Fingerprint {
    Sha256::digest(cert_der).into()
}

pub fn to_hex(fp: &Fingerprint) -> String {
    fp.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn from_hex(s: &str) -> Option<Fingerprint> {
    let s = s.trim();
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// `ring` plutôt qu'`aws-lc-rs` : il se compile sans cmake ni nasm, y compris avec
/// la chaîne GNU sous Windows. rustls le marque obsolète faute d'échange de
/// clés post-quantique ; à revoir quand aws-lc-rs sera simple à compiler partout.
#[allow(deprecated)]
fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn transport(server: bool) -> TransportConfig {
    let mut t = TransportConfig::default();
    t.max_idle_timeout(Some(IdleTimeout::try_from(IDLE_TIMEOUT).expect("délai valide")));
    t.datagram_receive_buffer_size(Some(256 * 1024));
    t.datagram_send_buffer_size(256 * 1024);
    t.max_concurrent_uni_streams(VarInt::from_u32(0));
    if server {
        // Le client ouvre un seul flux, et ne peut pas en ouvrir d'autres.
        t.max_concurrent_bidi_streams(VarInt::from_u32(1));
        // Mémoire bornée par joueur, même face à un client qui envoie vite.
        t.stream_receive_window(VarInt::from_u32(256 * 1024));
        t.receive_window(VarInt::from_u32(512 * 1024));
    } else {
        t.max_concurrent_bidi_streams(VarInt::from_u32(0));
        t.keep_alive_interval(Some(KEEP_ALIVE));
    }
    t
}

// ---------------------------------------------------------------- serveur

/// Certificat et clé du serveur.
pub struct ServerIdentity {
    cert: CertificateDer<'static>,
    key: Vec<u8>,
    pub fingerprint: Fingerprint,
}

const IDENTITY_MAGIC: &[u8; 4] = b"LXS1";

impl ServerIdentity {
    pub fn generate() -> anyhow::Result<Self> {
        let c = rcgen::generate_simple_self_signed(vec![SERVER_NAME.to_string()])?;
        let cert = c.cert.der().clone();
        Ok(Self { fingerprint: fingerprint_of(&cert), cert, key: c.key_pair.serialize_der() })
    }

    /// Lit le fichier, ou le crée au premier lancement (`true` dans ce cas).
    /// Garder ce fichier garde la même empreinte : les joueurs n'ont pas
    /// d'alerte. Le perdre ou le changer les oblige à faire confiance à nouveau.
    pub fn load_or_create(path: &Path) -> anyhow::Result<(Self, bool)> {
        match std::fs::read(path) {
            Ok(bytes) => Ok((Self::decode(&bytes).with_context(|| format!("{} illisible", path.display()))?, false)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let id = Self::generate()?;
                if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
                    std::fs::create_dir_all(dir)?;
                }
                std::fs::write(path, id.encode()).with_context(|| format!("écriture de {}", path.display()))?;
                restrict_permissions(path);
                Ok((id, true))
            }
            Err(e) => Err(e).with_context(|| format!("lecture de {}", path.display())),
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = IDENTITY_MAGIC.to_vec();
        out.extend_from_slice(&(self.cert.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.cert);
        out.extend_from_slice(&self.key);
        out
    }

    fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        let rest = bytes.strip_prefix(IDENTITY_MAGIC).context("format inconnu")?;
        let (len, rest) = rest.split_at_checked(4).context("fichier tronqué")?;
        let len = u32::from_le_bytes(len.try_into().expect("4 octets")) as usize;
        let (cert, key) = rest.split_at_checked(len).context("fichier tronqué")?;
        if key.is_empty() {
            bail!("clé absente");
        }
        Ok(Self { fingerprint: fingerprint_of(cert), cert: CertificateDer::from(cert.to_vec()), key: key.to_vec() })
    }
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_: &Path) {}

/// Point d'écoute UDP du serveur.
pub fn server_endpoint(addr: SocketAddr, id: &ServerIdentity) -> anyhow::Result<Endpoint> {
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(id.key.clone()));
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![id.cert.clone()], key)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    cfg.transport_config(Arc::new(transport(true)));
    Endpoint::server(cfg, addr).with_context(|| format!("écoute UDP sur {addr}"))
}

// ---------------------------------------------------------------- client

/// L'empreinte du serveur a changé depuis la dernière connexion.
#[derive(Debug, Clone, PartialEq)]
pub struct FingerprintChanged {
    pub expected: Fingerprint,
    pub got: Fingerprint,
}

impl fmt::Display for FingerprintChanged {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "l'empreinte du serveur a changé (attendue {}, reçue {}) : soit l'administrateur a changé \
             la clé du serveur, soit quelqu'un se fait passer pour lui",
            &to_hex(&self.expected)[..16],
            &to_hex(&self.got)[..16]
        )
    }
}

impl std::error::Error for FingerprintChanged {}

/// Accepte le certificat du serveur s'il a l'empreinte attendue (ou n'importe
/// lequel à la première connexion), et vérifie que le serveur en a la clé.
#[derive(Debug)]
struct PinnedVerifier {
    expected: Option<Fingerprint>,
    seen: Mutex<Option<Fingerprint>>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fp = fingerprint_of(end_entity);
        *self.seen.lock().unwrap() = Some(fp);
        match self.expected {
            Some(expected) if expected != fp => Err(rustls::Error::General("empreinte du serveur différente".into())),
            _ => Ok(ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 non accepté".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// Connexion établie : garder `endpoint` en vie aussi longtemps que `connection`.
pub struct ClientConnection {
    pub endpoint: Endpoint,
    pub connection: Connection,
    pub fingerprint: Fingerprint,
}

impl ClientConnection {
    /// Ferme proprement : le serveur voit la déconnexion tout de suite au lieu
    /// d'attendre [`IDLE_TIMEOUT`].
    pub async fn close(&self) {
        self.connection.close(VarInt::from_u32(0), b"au revoir");
        let _ = tokio::time::timeout(Duration::from_secs(1), self.endpoint.wait_idle()).await;
    }
}

/// Ouvre une connexion chiffrée. `expected` : empreinte retenue lors d'une
/// connexion précédente (`None` la première fois).
pub async fn connect(addr: SocketAddr, expected: Option<Fingerprint>) -> anyhow::Result<ClientConnection> {
    let bind: SocketAddr = if addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }.parse().expect("adresse valide");
    let endpoint = Endpoint::client(bind).context("ouverture d'un port UDP local")?;
    let provider = provider();
    let verifier = Arc::new(PinnedVerifier { expected, seen: Mutex::new(None), provider: provider.clone() });
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier.clone())
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut cfg = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    cfg.transport_config(Arc::new(transport(false)));

    let connecting = endpoint.connect_with(cfg, addr, SERVER_NAME)?;
    let result = tokio::time::timeout(CONNECT_TIMEOUT, connecting).await;
    let seen = *verifier.seen.lock().unwrap();
    match result {
        Err(_) => bail!("pas de réponse de {addr} en UDP (serveur arrêté, ou port UDP bloqué par un pare-feu ?)"),
        Ok(Err(e)) => match (expected, seen) {
            (Some(expected), Some(got)) if expected != got => Err(FingerprintChanged { expected, got }.into()),
            _ => Err(anyhow::Error::new(e).context(format!("connexion à {addr}"))),
        },
        Ok(Ok(connection)) => {
            let fingerprint = seen.context("certificat du serveur absent")?;
            Ok(ClientConnection { endpoint, connection, fingerprint })
        }
    }
}

// ---------------------------------------------------------------- commun

/// Valeur propre à cette session chiffrée, identique des deux côtés.
pub fn channel_binding(conn: &Connection) -> anyhow::Result<[u8; 32]> {
    let mut out = [0u8; 32];
    conn.export_keying_material(&mut out, BINDING_LABEL, b"")
        .map_err(|_| anyhow::anyhow!("liaison à la session impossible"))?;
    Ok(out)
}

/// Explique la fin d'une connexion en français.
pub fn describe(e: &ConnectionError) -> String {
    match e {
        ConnectionError::ApplicationClosed(_) | ConnectionError::LocallyClosed => "déconnexion".into(),
        ConnectionError::TimedOut => "connexion perdue (plus de réponse)".into(),
        ConnectionError::Reset => "connexion réinitialisée".into(),
        other => format!("erreur réseau : {other}"),
    }
}

/// Messages client envoyés en datagramme (non fiables, remplacés au tick suivant).
pub fn client_unreliable(msg: &ClientMsg) -> bool {
    matches!(msg, ClientMsg::Position { .. } | ClientMsg::EntityPositions { .. } | ClientMsg::Voice { .. })
}

/// Messages serveur envoyés en datagramme.
pub fn server_unreliable(msg: &ServerMsg) -> bool {
    matches!(msg, ServerMsg::Snapshot { .. } | ServerMsg::Voice { .. })
}

/// Datagramme : numéro croissant puis message (postcard).
pub fn encode_datagram<T: Serialize>(seq: u64, msg: &T) -> Bytes {
    Bytes::from(postcard::to_allocvec(&(seq, msg)).expect("message sérialisable"))
}

pub fn decode_datagram<T: DeserializeOwned>(bytes: &[u8]) -> Option<(u64, T)> {
    postcard::from_bytes(bytes).ok()
}

/// Écarte les datagrammes arrivés en retard (UDP ne garantit pas l'ordre) :
/// une position plus ancienne que la dernière reçue est ignorée.
#[derive(Default, Debug)]
pub struct SeqFilter {
    last: Option<u64>,
}

impl SeqFilter {
    pub fn accept(&mut self, seq: u64) -> bool {
        if self.last.is_some_and(|last| seq <= last) {
            return false;
        }
        self.last = Some(seq);
        true
    }
}

/// Découpe un snapshot en morceaux qui tiennent chacun dans un datagramme de
/// `max` octets. Tous les morceaux portent le même tick ; il y en a au moins un.
pub fn split_snapshot(tick: u64, players: Vec<PlayerState>, entities: Vec<EntityPos>, max: usize) -> Vec<ServerMsg> {
    fn size<T: Serialize>(v: &T) -> usize {
        postcard::to_allocvec(v).map(|b| b.len()).unwrap_or(64)
    }
    let budget = max.saturating_sub(SNAPSHOT_OVERHEAD).max(64);
    let mut out = Vec::new();
    let (mut p, mut e, mut used) = (Vec::new(), Vec::new(), 0usize);
    let flush = |out: &mut Vec<ServerMsg>, p: &mut Vec<PlayerState>, e: &mut Vec<EntityPos>, used: &mut usize| {
        out.push(ServerMsg::Snapshot { tick, players: std::mem::take(p), entities: std::mem::take(e) });
        *used = 0;
    };
    for player in players {
        let n = size(&player);
        if used + n > budget && (!p.is_empty() || !e.is_empty()) {
            flush(&mut out, &mut p, &mut e, &mut used);
        }
        used += n;
        p.push(player);
    }
    for entity in entities {
        let n = size(&entity);
        if used + n > budget && (!p.is_empty() || !e.is_empty()) {
            flush(&mut out, &mut p, &mut e, &mut used);
        }
        used += n;
        e.push(entity);
    }
    if !p.is_empty() || !e.is_empty() || out.is_empty() {
        flush(&mut out, &mut p, &mut e, &mut used);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use leonx_protocol::Vec3;

    #[test]
    fn snapshots_fit_in_datagrams() {
        let players: Vec<_> = (0..300)
            .map(|i| PlayerState { id: i * 1000, pos: Vec3::new(i as f32 * 1.5, -3.25, 1e6), heading: 359.9 })
            .collect();
        let entities: Vec<_> =
            (0..200).map(|i| EntityPos { id: i * 7919, pos: Vec3::new(1e5, 2e5, -3e5), heading: 12.5 }).collect();
        let parts = split_snapshot(u64::MAX - 1, players.clone(), entities.clone(), 1200);
        assert!(parts.len() > 1);
        let (mut np, mut ne) = (0, 0);
        for (i, part) in parts.iter().enumerate() {
            assert!(encode_datagram(u64::MAX - i as u64, part).len() <= 1200);
            let ServerMsg::Snapshot { tick, players, entities } = part else { panic!() };
            assert_eq!(*tick, u64::MAX - 1);
            np += players.len();
            ne += entities.len();
        }
        assert_eq!((np, ne), (300, 200));
        // Un snapshot vide est quand même envoyé (le client sait que personne n'est à portée).
        assert_eq!(split_snapshot(5, vec![], vec![], 1200).len(), 1);
    }

    #[test]
    fn datagrams_roundtrip_and_order() {
        let msg = ClientMsg::Position { pos: Vec3::new(1.0, 2.0, 3.0), heading: 90.0 };
        let bytes = encode_datagram(42, &msg);
        assert_eq!(decode_datagram::<ClientMsg>(&bytes), Some((42, msg)));
        assert_eq!(decode_datagram::<ClientMsg>(&[0xff, 0xff, 0xff]), None);
        let mut f = SeqFilter::default();
        assert!(f.accept(3) && f.accept(4) && !f.accept(4) && !f.accept(2) && f.accept(10));
    }

    #[test]
    fn identity_file_roundtrip() {
        let id = ServerIdentity::generate().unwrap();
        let back = ServerIdentity::decode(&id.encode()).unwrap();
        assert_eq!(back.fingerprint, id.fingerprint);
        assert!(ServerIdentity::decode(b"LXS1\xff\xff\xff\xff").is_err());
        assert!(ServerIdentity::decode(b"autre").is_err());
        assert_eq!(from_hex(&to_hex(&id.fingerprint)), Some(id.fingerprint));
    }

    /// Vraie connexion QUIC en local : flux, datagrammes, liaison à la session,
    /// et refus d'un serveur dont l'empreinte a changé.
    #[tokio::test]
    async fn quic_connection_end_to_end() {
        let id = ServerIdentity::generate().unwrap();
        let server = server_endpoint("127.0.0.1:0".parse().unwrap(), &id).unwrap();
        let addr = server.local_addr().unwrap();
        let srv = server.clone();
        let task = tokio::spawn(async move {
            let conn = srv.accept().await.unwrap().await.unwrap();
            let binding = channel_binding(&conn).unwrap();
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            let mut buf = [0u8; 5];
            tokio::io::AsyncReadExt::read_exact(&mut recv, &mut buf).await.unwrap();
            assert_eq!(&buf, b"hello");
            let d = conn.read_datagram().await.unwrap();
            conn.send_datagram(d).unwrap();
            tokio::io::AsyncWriteExt::write_all(&mut send, &binding).await.unwrap();
            send.finish().unwrap();
            let _ = conn.closed().await;
        });

        let c = connect(addr, None).await.unwrap();
        assert_eq!(c.fingerprint, id.fingerprint);
        let (mut send, mut recv) = c.connection.open_bi().await.unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut send, b"hello").await.unwrap();
        c.connection.send_datagram(encode_datagram(1, &"pos")).unwrap();
        let back = c.connection.read_datagram().await.unwrap();
        assert_eq!(decode_datagram::<String>(&back), Some((1, "pos".to_string())));
        let mut server_binding = [0u8; 32];
        tokio::io::AsyncReadExt::read_exact(&mut recv, &mut server_binding).await.unwrap();
        assert_eq!(server_binding, channel_binding(&c.connection).unwrap());
        c.close().await;
        task.await.unwrap();

        // Même adresse, autre clé : refusé.
        tokio::spawn(async move {
            if let Some(incoming) = server.accept().await {
                let _ = incoming.await;
            }
        });
        let wrong = [9u8; 32];
        let err = match connect(addr, Some(wrong)).await {
            Ok(_) => panic!("un serveur à l'empreinte inattendue doit être refusé"),
            Err(e) => e,
        };
        assert_eq!(
            err.downcast_ref::<FingerprintChanged>(),
            Some(&FingerprintChanged { expected: wrong, got: id.fingerprint })
        );
    }
}
