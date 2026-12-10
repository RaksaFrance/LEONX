//! Client LEONX sans le jeu.
//!
//! - Mode interactif : `leonx-client --name Alice` puis tapez dans le terminal.
//!   Un texte normal part dans le chat, `/cmd` lance une commande serveur,
//!   `!event nom {"json":1}` envoie un `TriggerServerEvent`, `!quit` quitte.
//! - Mode bots : `leonx-client --bots 50` simule 50 joueurs qui se déplacent.

use anyhow::{bail, Context};
use clap::Parser;
use leonx_protocol::{read_msg, write_msg, ClientMsg, ServerMsg, Vec3, PROTOCOL_VERSION};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::tcp::OwnedReadHalf;
use tokio::net::TcpStream;
use tokio::sync::mpsc;

#[derive(Parser)]
#[command(version, about = "Client LEONX sans le jeu (tests et bots)")]
struct Args {
    /// Adresse du serveur (hôte:port)
    #[arg(long, default_value = "127.0.0.1:30120")]
    server: String,
    /// Pseudo
    #[arg(long, default_value = "Joueur")]
    name: String,
    /// Nombre de bots à connecter (0 = mode interactif)
    #[arg(long, default_value_t = 0)]
    bots: u32,
}

struct Session {
    reader: OwnedReadHalf,
    out: mpsc::UnboundedSender<ClientMsg>,
    player_id: u32,
}

async fn connect(server: &str, name: &str) -> anyhow::Result<Session> {
    let stream = TcpStream::connect(server).await.with_context(|| format!("connexion à {server}"))?;
    stream.set_nodelay(true)?;
    let (mut reader, mut writer) = stream.into_split();
    write_msg(&mut writer, &ClientMsg::Hello { protocol: PROTOCOL_VERSION, name: name.to_string() }).await?;
    let player_id = match read_msg::<ServerMsg, _>(&mut reader).await?.context("connexion fermée")? {
        ServerMsg::Welcome { player_id, .. } => player_id,
        ServerMsg::Rejected { reason } => bail!("refusé : {reason}"),
        other => bail!("réponse inattendue : {other:?}"),
    };
    let (out, mut rx) = mpsc::unbounded_channel::<ClientMsg>();
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if write_msg(&mut writer, &msg).await.is_err() {
                break;
            }
        }
    });
    Ok(Session { reader, out, player_id })
}

/// Simule un déplacement en cercle autour de `center` (partagé pour les téléportations).
fn spawn_walker(out: mpsc::UnboundedSender<ClientMsg>, center: Arc<Mutex<Vec3>>, phase: f32) {
    tokio::spawn(async move {
        let start = Instant::now();
        let mut interval = tokio::time::interval(Duration::from_millis(100));
        loop {
            interval.tick().await;
            let t = start.elapsed().as_secs_f32() * 0.2 + phase;
            let c = *center.lock().unwrap();
            let pos = Vec3::new(c.x + t.cos() * 10.0, c.y + t.sin() * 10.0, c.z);
            let heading = (t.to_degrees() + 90.0) % 360.0;
            if out.send(ClientMsg::Position { pos, heading }).is_err() {
                break;
            }
        }
    });
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    if args.bots > 0 {
        run_bots(&args).await
    } else {
        run_interactive(&args).await
    }
}

async fn run_interactive(args: &Args) -> anyhow::Result<()> {
    let Session { mut reader, out, player_id } = connect(&args.server, &args.name).await?;
    println!("Connecté à {} en tant que {} (#{player_id}). Tapez !help.", args.server, args.name);

    let center = Arc::new(Mutex::new(Vec3::default()));
    spawn_walker(out.clone(), center.clone(), 0.0);

    let input = out.clone();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut line = String::new();
        while stdin.read_line(&mut line).map(|n| n > 0).unwrap_or(false) {
            let text = line.trim().to_string();
            line.clear();
            if text.is_empty() {
                continue;
            }
            let msg = if text == "!quit" {
                std::process::exit(0);
            } else if text == "!help" {
                println!("texte → chat | /cmd → commande serveur | !event nom {{json}} → événement serveur | !ping | !quit");
                continue;
            } else if text == "!ping" {
                let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
                ClientMsg::Ping { t }
            } else if let Some(rest) = text.strip_prefix("!event ") {
                let (name, json) = rest.split_once(' ').unwrap_or((rest, "null"));
                match serde_json::from_str(json) {
                    Ok(payload) => ClientMsg::ServerEvent { name: name.to_string(), payload },
                    Err(e) => {
                        println!("JSON invalide : {e}");
                        continue;
                    }
                }
            } else {
                ClientMsg::Chat { text }
            };
            if input.send(msg).is_err() {
                break;
            }
        }
    });

    let mut names: HashMap<u32, String> = HashMap::new();
    let mut last_visible = usize::MAX;
    while let Some(msg) = read_msg::<ServerMsg, _>(&mut reader).await? {
        match msg {
            ServerMsg::Chat { from: Some(from), text } => println!("[{from}] {text}"),
            ServerMsg::Chat { from: None, text } => println!("* {text}"),
            ServerMsg::PlayerJoined { id, name } => {
                println!("→ {name} (#{id}) est là");
                names.insert(id, name);
            }
            ServerMsg::PlayerLeft { id } => {
                println!("← {} est parti", names.remove(&id).unwrap_or_else(|| format!("#{id}")));
            }
            ServerMsg::ClientEvent { name, payload } => println!("[événement] {name} {payload}"),
            ServerMsg::Teleport { pos } => {
                println!("[téléporté] ({:.1}, {:.1}, {:.1})", pos.x, pos.y, pos.z);
                *center.lock().unwrap() = pos;
            }
            ServerMsg::Snapshot { players, .. } => {
                if players.len() != last_visible {
                    last_visible = players.len();
                    println!("[sync] {} joueur(s) à proximité", players.len());
                }
            }
            ServerMsg::Pong { t } => {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis() as u64;
                println!("ping : {} ms", now.saturating_sub(t));
            }
            ServerMsg::Kicked { reason } => {
                println!("Expulsé : {reason}");
                break;
            }
            ServerMsg::Welcome { .. } | ServerMsg::Rejected { .. } => {}
        }
    }
    println!("Déconnecté.");
    Ok(())
}

async fn run_bots(args: &Args) -> anyhow::Result<()> {
    let mut tasks = Vec::new();
    for i in 0..args.bots {
        let server = args.server.clone();
        let name = format!("{}{}", args.name, i + 1);
        tasks.push(tokio::spawn(async move {
            let Session { mut reader, out, .. } = match connect(&server, &name).await {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("{name} : {e:#}");
                    return 0u64;
                }
            };
            let center = Arc::new(Mutex::new(Vec3::new((i % 10) as f32 * 30.0, (i / 10) as f32 * 30.0, 0.0)));
            spawn_walker(out, center.clone(), i as f32);
            let mut snapshots = 0u64;
            while let Ok(Some(msg)) = read_msg::<ServerMsg, _>(&mut reader).await {
                match msg {
                    ServerMsg::Snapshot { .. } => snapshots += 1,
                    ServerMsg::Teleport { pos } => *center.lock().unwrap() = pos,
                    ServerMsg::Kicked { .. } => break,
                    _ => {}
                }
            }
            snapshots
        }));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    println!("{} bots lancés. Ctrl+C pour arrêter.", args.bots);
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = futures_join(tasks) => println!("tous les bots ont été déconnectés"),
    }
    Ok(())
}

async fn futures_join(tasks: Vec<tokio::task::JoinHandle<u64>>) {
    for t in tasks {
        let _ = t.await;
    }
}
