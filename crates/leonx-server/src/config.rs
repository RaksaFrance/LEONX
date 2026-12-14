use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub name: String,
    pub max_players: u32,
    pub bind: String,
    pub port: u16,
    pub http_port: Option<u16>,
    pub tick_rate: u32,
    pub cull_distance: f32,
    pub resources_dir: PathBuf,
    pub resources: Vec<String>,
    pub convars: BTreeMap<String, String>,

    /// Durée maximale d'un appel de script, en millisecondes (watchdog).
    pub script_timeout_ms: u64,
    /// Mémoire maximale par resource, en Mo.
    pub script_memory_mb: usize,
    /// Un appel de script plus long que ce seuil est signalé (ms).
    pub slow_call_ms: u64,

    /// Vitesse maximale acceptée d'un joueur, en m/s (anti-téléportation).
    pub max_speed: f32,
    /// Connexions simultanées maximales par adresse IP (127.0.0.1 exempté).
    pub max_connections_per_ip: u32,
    /// Messages en attente d'envoi par joueur avant de le considérer trop lent.
    pub send_queue: usize,
    pub rate_limit: RateLimit,

    /// Fichier SQLite partagé par les resources.
    pub database: PathBuf,
    /// Durée maximale d'une requête SQL, en millisecondes.
    pub db_timeout_ms: u64,

    /// Mot de passe du serveur (vide = aucun).
    pub password: String,
    /// Liste blanche : seuls les joueurs ayant la permission `leonx.join` entrent.
    pub whitelist: bool,
    pub permissions: crate::perms::PermissionsConfig,
    pub entities: crate::entities::EntityConfig,

    /// Certificat et clé du serveur (créés au premier lancement). Le garder :
    /// les joueurs retiennent son empreinte.
    pub server_key: PathBuf,
    pub streaming: crate::streaming::StreamingConfig,
    pub combat: crate::combat::CombatConfig,
    pub voice: crate::voice::VoiceConfig,
    /// Comptes LEONX centralisés (service `leonx-comptes`).
    pub accounts: AccountsConfig,
    /// Empreinte du certificat, calculée au démarrage (pas dans le fichier).
    #[serde(skip)]
    pub fingerprint: String,
}

/// Comptes LEONX : le joueur joint à sa connexion un ticket signé par le
/// service de comptes, que le serveur vérifie avec sa clé publique.
#[derive(Deserialize, Debug, Clone, Default)]
#[serde(default, deny_unknown_fields)]
pub struct AccountsConfig {
    /// Clé publique du service (64 caractères hexadécimaux, affichée par
    /// `leonx-comptes` au démarrage). Vide : les comptes sont ignorés.
    pub public_key: String,
    /// Refuser les joueurs sans compte LEONX.
    pub required: bool,
    /// Adresse du service, indiquée aux joueurs (pour créer un compte).
    pub url: String,
}

impl AccountsConfig {
    pub fn key(&self) -> Option<[u8; 32]> {
        leonx_protocol::account::key_from_hex(self.public_key.trim())
    }
}

/// Limites de débit par joueur (protection contre le flood).
#[derive(Deserialize, Debug, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct RateLimit {
    /// Tous messages confondus (positions comprises), par seconde.
    pub messages_per_sec: f64,
    pub messages_burst: f64,
    /// Événements réseau (`TriggerServerEvent`), par seconde.
    pub events_per_sec: f64,
    pub events_burst: f64,
    /// Messages de chat et commandes, par seconde.
    pub chat_per_sec: f64,
    pub chat_burst: f64,
    /// Trames de voix par seconde (une trame = 20 ms : 50/s en parlant).
    /// Comptées à part : la voix ne consomme pas le budget général.
    pub voice_per_sec: f64,
    pub voice_burst: f64,
    /// Taille maximale des données d'un événement réseau, en octets.
    pub max_event_payload: usize,
    /// Messages refusés avant expulsion…
    pub violations_before_kick: u32,
    /// …chacun oublié au bout d'un moment : tant de refus pardonnés par
    /// seconde (0 : jamais). Un joueur qui colle quelques lignes de temps en
    /// temps n'est pas expulsé au bout de la soirée ; un robot qui inonde
    /// l'est aussitôt.
    pub violations_forgiven_per_sec: f64,
    /// Un même message de chat (casse, espaces et ponctuation ignorés)
    /// accepté au plus tant de fois par fenêtre (0 : pas de filtre).
    pub chat_repeat_max: u32,
    pub chat_repeat_window_secs: u64,
}

impl Default for RateLimit {
    fn default() -> Self {
        Self {
            messages_per_sec: 60.0,
            messages_burst: 120.0,
            events_per_sec: 20.0,
            events_burst: 40.0,
            chat_per_sec: 2.0,
            chat_burst: 6.0,
            voice_per_sec: 60.0,
            voice_burst: 100.0,
            max_event_payload: 16 * 1024,
            violations_before_kick: 100,
            violations_forgiven_per_sec: 1.0,
            chat_repeat_max: 2,
            chat_repeat_window_secs: 60,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            name: "Serveur LEONX".into(),
            max_players: 32,
            bind: "0.0.0.0".into(),
            port: leonx_protocol::DEFAULT_PORT,
            http_port: None,
            tick_rate: 20,
            cull_distance: 500.0,
            resources_dir: "dist/resources".into(),
            resources: Vec::new(),
            convars: BTreeMap::new(),
            script_timeout_ms: 500,
            script_memory_mb: 64,
            slow_call_ms: 10,
            max_speed: 150.0,
            max_connections_per_ip: 8,
            send_queue: 512,
            rate_limit: RateLimit::default(),
            database: "leonx.db".into(),
            db_timeout_ms: 250,
            password: String::new(),
            whitelist: false,
            permissions: Default::default(),
            entities: Default::default(),
            server_key: "leonx-server.key".into(),
            streaming: Default::default(),
            combat: Default::default(),
            voice: Default::default(),
            accounts: Default::default(),
            fingerprint: String::new(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        if !path.exists() {
            tracing::warn!("{} introuvable, configuration par défaut", path.display());
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path)?;
        let mut cfg: Config = toml::from_str(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        cfg.tick_rate = cfg.tick_rate.clamp(1, 128);
        cfg.send_queue = cfg.send_queue.max(32);
        cfg.cull_distance = cfg.cull_distance.max(1.0);
        if !cfg.accounts.public_key.trim().is_empty() && cfg.accounts.key().is_none() {
            anyhow::bail!("[accounts] public_key : 64 caractères hexadécimaux attendus (clé affichée par leonx-comptes)");
        }
        if cfg.accounts.required && cfg.accounts.key().is_none() {
            anyhow::bail!("[accounts] required = true demande la clé publique du service (public_key)");
        }
        for issue in cfg.voice.sanitize() {
            tracing::warn!("{issue}");
        }
        Ok(cfg)
    }

    pub fn http_port(&self) -> u16 {
        self.http_port.unwrap_or(self.port.wrapping_add(1))
    }

    pub fn script_limits(&self) -> leonx_script_host::Limits {
        leonx_script_host::Limits {
            timeout: std::time::Duration::from_millis(self.script_timeout_ms.max(1)),
            memory_bytes: self.script_memory_mb.max(1) * 1024 * 1024,
            slow_call: std::time::Duration::from_millis(self.slow_call_ms),
        }
    }
}
