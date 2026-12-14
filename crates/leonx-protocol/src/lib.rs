//! Protocole réseau LEONX.
//!
//! Le transport (QUIC sur UDP, chiffré) est dans `leonx-net`. Sur le flux
//! fiable, chaque message est une trame : longueur sur 4 octets (big-endian) puis le
//! message encodé avec postcard (binaire compact : environ 3 à 5 fois plus
//! petit et plus rapide à encoder que du JSON). Les données libres des
//! événements (`payload`) restent du texte JSON, pour les scripts.
//!
//! Compatibilité : `Hello` doit rester la première variante de [`ClientMsg`],
//! et `Welcome` / `Rejected` les deux premières de [`ServerMsg`], pour que
//! deux versions différentes puissent au moins se dire qu'elles le sont.

pub mod account;
pub mod auth;
pub mod ped;

use serde::{Deserialize, Serialize};
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Incrémenté à chaque changement incompatible du protocole.
pub const PROTOCOL_VERSION: u32 = 13;
/// Port de jeu par défaut. Le port HTTP (infos du serveur) est `port + 1`.
pub const DEFAULT_PORT: u16 = 30120;
/// Taille maximale d'une trame envoyée par le serveur.
pub const MAX_FRAME_LEN: usize = 1024 * 1024;
/// Taille maximale d'une trame envoyée par un client : le serveur refuse
/// au-delà (protection contre les clients malveillants).
pub const MAX_CLIENT_FRAME_LEN: usize = 64 * 1024;

pub type PlayerId = u32;
/// Identifiant réseau d'une entité (véhicule, objet, PNJ), attribué par le serveur.
pub type EntityId = u32;
/// Positions d'entités par message `EntityPositions` (tient dans un datagramme).
pub const MAX_ENTITY_POSITIONS: usize = 40;
/// Taille maximale d'une trame audio (Opus 20 ms à 64 kb/s : 160 octets).
pub const MAX_VOICE_FRAME: usize = 512;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
pub struct Vec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

impl Vec3 {
    pub const fn new(x: f32, y: f32, z: f32) -> Self {
        Self { x, y, z }
    }

    pub fn distance(self, other: Vec3) -> f32 {
        let (dx, dy, dz) = (self.x - other.x, self.y - other.y, self.z - other.z);
        (dx * dx + dy * dy + dz * dz).sqrt()
    }

    pub fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite() && self.z.is_finite()
    }
}

/// Messages envoyés par le client au serveur.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ClientMsg {
    Hello { protocol: u32, name: String },
    Position { pos: Vec3, heading: f32 },
    Chat { text: String },
    /// Équivalent de `TriggerServerEvent`.
    ServerEvent { name: String, payload: String },
    Ping { t: u64 },
    /// Réponse au défi `ServerMsg::Challenge` (voir [`auth`]).
    /// `ticket` : ticket du service de comptes (voir [`account`]), si le
    /// joueur a un compte LEONX.
    Auth { public_key: [u8; 32], signature: Vec<u8>, password: Option<String>, ticket: Option<account::SignedTicket> },
    /// Positions des entités dont ce client est propriétaire réseau (refusées
    /// sinon) : toutes en un message, [`MAX_ENTITY_POSITIONS`] au plus.
    EntityPositions { list: Vec<EntityPos> },
    /// Demande à monter dans un véhicule (le serveur vérifie distance, verrou, place).
    EnterVehicle { id: EntityId, seat: u8 },
    LeaveVehicle,
    /// Arme en main (doit avoir été donnée par le serveur).
    SelectWeapon { weapon: String },
    /// Tir (ou coup) avec l'arme en main. `target` : ce que le client dit
    /// avoir touché, `hit` : point d'impact. Le serveur vérifie tout
    /// (arme, cadence, munitions, portée, position de la cible) et calcule
    /// lui-même les dégâts.
    Shoot { target: Option<Target>, hit: Vec3, headshot: bool },
    Reload,
    /// Trame audio compressée (le serveur ne la décode pas). Le client dit
    /// seulement sur quel canal il parle : c'est le serveur qui choisit qui
    /// l'entend (portée, canal radio, appel).
    Voice { seq: u32, target: VoiceTarget, data: Vec<u8> },
    /// Change la portée de la voix (indice dans `VoiceConfig.ranges`).
    VoiceRange { level: u8 },
}

/// Messages envoyés par le serveur au client.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ServerMsg {
    /// `name` : le pseudo retenu par le serveur (le nom du compte LEONX
    /// s'il y en a un, sinon celui demandé).
    Welcome { player_id: PlayerId, server_name: String, tick_rate: u32, name: String },
    Rejected { reason: String },
    /// `verified` : connecté avec un compte LEONX (pseudo = nom du compte).
    PlayerJoined { id: PlayerId, name: String, verified: bool },
    PlayerLeft { id: PlayerId },
    /// Positions des joueurs et entités à portée.
    Snapshot { tick: u64, players: Vec<PlayerState>, entities: Vec<EntityPos> },
    Chat { from: Option<String>, text: String },
    /// Équivalent de `TriggerClientEvent`.
    ClientEvent { name: String, payload: String },
    Teleport { pos: Vec3 },
    Kicked { reason: String },
    Pong { t: u64 },
    /// Scripts client à exécuter. Envoyé après `Welcome`, puis à chaque
    /// start/stop/restart de resource. Les fichiers se téléchargent sur
    /// `http://hôte:http_port/client/<nom>.wasm`.
    /// `assets` : fichiers streamés (dossier `stream/` des resources), à
    /// télécharger sur `http://hôte:http_port/assets/<empreinte>`.
    Resources { http_port: u16, resources: Vec<ClientResource>, assets: Vec<StreamAsset> },
    /// Envoyé après `Hello` si la version est bonne : le client doit signer
    /// `nonce` (voir [`auth`]). `password` : le serveur demande un mot de passe.
    Challenge { nonce: [u8; 32], password: bool },
    /// Une entité entre dans la zone du joueur (ou vient d'être créée) : état complet.
    EntityCreated { entity: EntityInfo },
    /// L'entité sort de la zone du joueur ou a été supprimée.
    EntityRemoved { id: EntityId },
    /// Nouveau propriétaire réseau (celui qui simule l'entité).
    EntityOwner { id: EntityId, owner: Option<PlayerId> },
    /// Position imposée par le serveur (script, correction anti-triche).
    EntityTeleport { id: EntityId, pos: Vec3, heading: f32 },
    /// Place d'un véhicule occupée ou libérée.
    Seat { vehicle: EntityId, seat: u8, player: Option<PlayerId> },
    /// Valeur d'un state bag modifiée (`None` : clé supprimée). Valeur en JSON.
    StateBag { bag: Bag, key: String, value: Option<String> },
    /// Santé ou tâche d'un PNJ modifiée.
    PedUpdate { id: EntityId, ped: ped::PedInfo },
    /// Armes du joueur (après un changement fait par le serveur).
    Loadout { current: String, weapons: Vec<WeaponSlot> },
    /// Santé et armure d'un joueur (envoyé à la victime et au tireur).
    Health { player: PlayerId, health: u16, armor: u16 },
    /// Tir validé, pour les effets (joueurs à portée).
    Shot { shooter: PlayerId, weapon: String, hit: Vec3 },
    /// Santé d'un véhicule modifiée (dégâts, réparation, destruction).
    VehicleUpdate { id: EntityId, vehicle: VehicleInfo },
    /// Explosion, toujours décidée par le serveur (pour les effets).
    Explosion { pos: Vec3, radius: f32 },
    /// Voix d'un joueur. `gain` : volume conseillé (0-255, selon la distance).
    Voice { from: PlayerId, seq: u32, target: VoiceTarget, gain: u8, data: Vec<u8> },
    /// État vocal du joueur : portées possibles, portée choisie, canal radio,
    /// appel en cours, muet (imposé par le serveur).
    VoiceConfig { ranges: Vec<f32>, level: u8, radio: Option<u32>, call: Option<u32>, muted: bool },
}

/// Canal sur lequel un joueur parle.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceTarget {
    /// Les joueurs proches (portée choisie).
    Proximity,
    /// Le canal radio attribué par le serveur.
    Radio,
    /// L'appel téléphonique en cours.
    Call,
}

/// Santé d'un véhicule. Carrosserie à 0 : détruit (il explose). Moteur à 0 :
/// il n'avance plus qu'au pas.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct VehicleInfo {
    pub body: u16,
    pub engine: u16,
    pub destroyed: bool,
}

/// Cible d'un tir.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Player(PlayerId),
    Entity(EntityId),
}

/// Une arme possédée : munitions dans le chargeur et en réserve.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct WeaponSlot {
    pub name: String,
    pub clip: u16,
    pub ammo: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct PlayerState {
    pub id: PlayerId,
    pub pos: Vec3,
    pub heading: f32,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum EntityKind {
    Vehicle,
    Object,
    Ped,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct EntityPos {
    pub id: EntityId,
    pub pos: Vec3,
    pub heading: f32,
}

/// État complet d'une entité, envoyé quand elle entre dans la zone d'un joueur.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct EntityInfo {
    pub id: EntityId,
    pub kind: EntityKind,
    pub model: String,
    pub pos: Vec3,
    pub heading: f32,
    pub owner: Option<PlayerId>,
    /// Occupant de chaque place (0 = conducteur). Vide hors véhicules.
    pub seats: Vec<Option<PlayerId>>,
    /// State bag de l'entité : clé → valeur JSON.
    pub state: Vec<(String, String)>,
    /// PNJ seulement : santé et tâche.
    pub ped: Option<ped::PedInfo>,
    /// Véhicules seulement : santé.
    pub vehicle: Option<VehicleInfo>,
}

/// Propriétaire d'un state bag (données répliquées par le serveur, à la
/// manière des state bags de FiveM).
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Bag {
    Global,
    Player(PlayerId),
    Entity(EntityId),
}

/// Script client d'une resource.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ClientResource {
    pub name: String,
    /// SHA-256 du fichier `.wasm`, en hexadécimal.
    pub hash: String,
    pub size: u64,
}

/// Fichier streamé par une resource (modèle, texture, carte, son, données…).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct StreamAsset {
    pub resource: String,
    /// Chemin dans le dossier `stream/` de la resource, avec des `/`.
    pub name: String,
    /// SHA-256 du fichier, en hexadécimal : sert aussi d'adresse de téléchargement.
    pub hash: String,
    pub size: u64,
}

/// Réponse de `GET /info.json`, lue par le launcher.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct ServerInfo {
    pub name: String,
    pub players: u32,
    pub max_players: u32,
    pub resources: Vec<String>,
    pub protocol: u32,
    pub version: String,
    /// Le serveur demande un mot de passe.
    #[serde(default)]
    pub password: bool,
    /// Empreinte SHA-256 du certificat du serveur (hexadécimal), pour vérifier
    /// qu'on parle bien au même serveur que la dernière fois.
    #[serde(default)]
    pub fingerprint: String,
    /// Service de comptes LEONX accepté par ce serveur (vide : comptes ignorés).
    #[serde(default)]
    pub accounts_url: String,
    /// Le serveur refuse les joueurs sans compte LEONX.
    #[serde(default)]
    pub accounts_required: bool,
}

/// Élément de `GET /players.json`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct PlayerListEntry {
    pub id: PlayerId,
    pub name: String,
    /// Connecté avec un compte LEONX.
    #[serde(default)]
    pub verified: bool,
}

/// Lit une trame. Renvoie `Ok(None)` si la connexion est fermée proprement.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R, max_len: usize) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len) as usize;
    if len > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("trame trop grande ({len} octets)"),
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    Ok(Some(buf))
}

/// Lit et décode un message. Renvoie `Ok(None)` si la connexion est fermée.
pub async fn read_msg<T, R>(r: &mut R, max_len: usize) -> io::Result<Option<T>>
where
    T: for<'de> Deserialize<'de>,
    R: AsyncRead + Unpin,
{
    match read_frame(r, max_len).await? {
        None => Ok(None),
        Some(buf) => postcard::from_bytes(&buf)
            .map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
    }
}

/// Encode et envoie un message.
pub async fn write_msg<T, W>(w: &mut W, msg: &T) -> io::Result<()>
where
    T: Serialize,
    W: AsyncWrite + Unpin,
{
    let body = postcard::to_stdvec(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if body.len() > MAX_FRAME_LEN {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "message trop grand"));
    }
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(&body);
    w.write_all(&frame).await?;
    w.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn roundtrip() {
        let msgs = vec![
            ClientMsg::Hello { protocol: PROTOCOL_VERSION, name: "Alice".into() },
            ClientMsg::Position { pos: Vec3::new(1.0, 2.0, 3.0), heading: 90.0 },
            ClientMsg::ServerEvent { name: "x".into(), payload: r#"{"a":1}"#.into() },
            ClientMsg::Auth { public_key: [3; 32], signature: vec![1; 64], password: Some("pw".into()), ticket: None },
        ];
        let mut buf = Vec::new();
        for m in &msgs {
            write_msg(&mut buf, m).await.unwrap();
        }
        let mut cursor = io::Cursor::new(buf);
        for m in &msgs {
            let got: ClientMsg = read_msg(&mut cursor, MAX_CLIENT_FRAME_LEN).await.unwrap().unwrap();
            assert_eq!(&got, m);
        }
        assert!(read_msg::<ClientMsg, _>(&mut cursor, MAX_CLIENT_FRAME_LEN).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn rejects_oversized_frame() {
        let mut data = ((MAX_FRAME_LEN + 1) as u32).to_be_bytes().to_vec();
        data.extend_from_slice(b"{}");
        let mut cursor = io::Cursor::new(data);
        assert!(read_frame(&mut cursor, MAX_FRAME_LEN).await.is_err());
    }
}

#[cfg(test)]
mod size_tests {
    use super::*;

    /// Le format binaire doit rester nettement plus compact que du JSON pour
    /// le message le plus fréquent (la synchronisation des joueurs).
    #[test]
    fn snapshot_is_compact() {
        let players: Vec<PlayerState> = (0..32)
            .map(|i| PlayerState { id: i, pos: Vec3::new(i as f32 * 10.5, -250.25, 31.0), heading: 180.0 })
            .collect();
        let msg = ServerMsg::Snapshot { tick: 123_456, players, entities: Vec::new() };
        let binary = postcard::to_stdvec(&msg).unwrap().len();
        let json = serde_json::to_vec(&msg).unwrap().len();
        assert!(binary * 3 < json, "binaire {binary} octets, JSON {json} octets");
    }
}
