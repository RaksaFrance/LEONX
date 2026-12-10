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
    pub script_fuel: u64,
    pub convars: BTreeMap<String, String>,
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
            script_fuel: 50_000_000,
            convars: BTreeMap::new(),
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
        Ok(cfg)
    }

    pub fn http_port(&self) -> u16 {
        self.http_port.unwrap_or(self.port.wrapping_add(1))
    }
}
