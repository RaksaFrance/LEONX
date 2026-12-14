//! Client LEONX sans le jeu.
//!
//! - Mode interactif : `leonx-client --name Alice` puis tapez dans le terminal.
//!   Un texte normal part dans le chat, `/cmd` lance une commande (d'abord
//!   celles des scripts client, sinon celles du serveur), `!event nom {"json":1}`
//!   envoie un `TriggerServerEvent`, `!quit` quitte.
//! - Mode bots : `leonx-client --bots 50` simule 50 joueurs qui se déplacent.
//!
//! Les scripts client publiés par le serveur sont téléchargés, vérifiés
//! (SHA-256), mis en cache et exécutés dans le moteur WebAssembly isolé.

mod assets;
mod audio;
mod game;
mod known;
mod natives;
mod resources;
mod chat;
mod window;

pub use leonx_profile::{account, identity};

use anyhow::{bail, Context};
use clap::Parser;
use leonx_protocol::auth::Identity;
use leonx_protocol::{read_msg, write_msg, ClientMsg, ServerMsg, Vec3, MAX_FRAME_LEN, PROTOCOL_VERSION};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use leonx_net::quinn::VarInt;
use leonx_net::{client_unreliable, decode_datagram, encode_datagram, server_unreliable, ClientConnection, FingerprintChanged};
use tokio::sync::mpsc;

#[derive(Parser)]
#[command(version, about = "Client LEONX sans le jeu (tests, scripts client et bots)")]
pub struct Args {
    /// Adresse du serveur (hôte:port)
    #[arg(long, default_value = "127.0.0.1:30120")]
    server: String,
    /// Pseudo
    #[arg(long, default_value = "Joueur")]
    name: String,
    /// Nombre de bots à connecter (0 = mode interactif)
    #[arg(long, default_value_t = 0)]
    bots: u32,
    /// Profil d'identité (plusieurs comptes sur un même PC : alice, bob…)
    #[arg(long, default_value = "default")]
    profile: String,
    /// Mot de passe du serveur, s'il en a un
    #[arg(long)]
    password: Option<String>,
    /// Ouvre le micro et le haut-parleur (chat vocal) dès la connexion
    #[arg(long)]
    audio: bool,
    /// Ouvre une fenêtre qui dessine les panneaux d'interface des scripts
    /// (souris, clavier, Échap), en plus du terminal
    #[arg(long)]
    fenetre: bool,
    /// Adresse du service de comptes LEONX (http://hôte:port), pour créer ou
    /// lier un compte (`!compte`). Retenue ensuite avec le compte.
    #[arg(long)]
    comptes: Option<String>,
}

/// Le compte LEONX du profil : le service à utiliser, et un ticket pour
/// cette connexion si ce PC est lié à un compte.
fn account_ticket(args: &Args, identity: &Identity) -> (Option<String>, Option<leonx_protocol::account::SignedTicket>) {
    let saved = account::load(&args.profile);
    let Some(url) = args.comptes.clone().or_else(|| saved.as_ref().map(|s| s.url.clone())) else {
        return (None, None);
    };
    match account::ticket(&url, identity) {
        Ok((st, s)) => {
            println!("Compte LEONX : {} ({})", s.name, s.account);
            if saved.as_ref() != Some(&s) {
                if let Err(e) = account::save(&args.profile, &s) {
                    eprintln!("compte : {e:#}");
                }
            }
            (Some(url), Some(st))
        }
        Err(e) => {
            if saved.is_some_and(|s| !s.account.is_empty()) {
                println!("Compte LEONX : pas de ticket ({e:#}) ; connexion sans compte.");
            }
            (Some(url), None)
        }
    }
}

pub struct Session {
    /// Messages du serveur : flux fiable et datagrammes (snapshots) mêlés.
    pub incoming: mpsc::UnboundedReceiver<ServerMsg>,
    pub out: mpsc::UnboundedSender<ClientMsg>,
    pub player_id: u32,
    pub server_name: String,
    /// Le pseudo retenu par le serveur (le nom du compte LEONX s'il y en a un).
    pub name: String,
    pub link: Arc<ClientConnection>,
}

impl Session {
    /// Pourquoi la connexion s'est terminée, si le réseau le sait.
    pub fn end_reason(link: &ClientConnection) -> Option<String> {
        link.connection.close_reason().map(|e| leonx_net::describe(&e))
    }
}

/// Connexion QUIC (UDP, chiffrée) puis authentification. `remember` : vérifier
/// et retenir l'empreinte du serveur (désactivé pour les bots, éphémères).
pub async fn connect(
    server: &str,
    name: &str,
    identity: &Identity,
    password: Option<&str>,
    remember: bool,
    ticket: Option<leonx_protocol::account::SignedTicket>,
) -> anyhow::Result<Session> {
    let addr = tokio::net::lookup_host(server)
        .await
        .with_context(|| format!("adresse {server}"))?
        .next()
        .with_context(|| format!("adresse {server} introuvable"))?;
    let expected = if remember { known::lookup(server) } else { None };
    let link = match leonx_net::connect(addr, expected).await {
        Ok(link) => Arc::new(link),
        Err(e) => {
            if let Some(changed) = e.downcast_ref::<FingerprintChanged>() {
                bail!(
                    "{changed}.\nSi l'administrateur confirme le changement (nouvelle empreinte {}), \
                     retirez la ligne `{server}` de {}",
                    leonx_net::to_hex(&changed.got),
                    known::path().display()
                );
            }
            return Err(e);
        }
    };
    let conn = link.connection.clone();
    let binding = leonx_net::channel_binding(&conn)?;
    let (mut writer, mut reader) = conn.open_bi().await.context("ouverture du flux")?;

    write_msg(&mut writer, &ClientMsg::Hello { protocol: PROTOCOL_VERSION, name: name.to_string() }).await?;
    // Le serveur envoie un défi : on le signe avec notre clé, lié à cette
    // session chiffrée (voir leonx_protocol::auth).
    match read_msg::<ServerMsg, _>(&mut reader, MAX_FRAME_LEN).await?.context("connexion fermée")? {
        ServerMsg::Challenge { nonce, password: required } => {
            if required && password.is_none() {
                bail!("ce serveur demande un mot de passe (--password)");
            }
            let auth = ClientMsg::Auth {
                public_key: identity.public_key(),
                signature: identity.sign_challenge(&nonce, &binding),
                password: password.map(str::to_string),
                ticket,
            };
            write_msg(&mut writer, &auth).await?;
        }
        ServerMsg::Rejected { reason } => bail!("refusé : {reason}"),
        other => bail!("réponse inattendue : {other:?}"),
    }
    let (player_id, server_name, given) = match read_msg::<ServerMsg, _>(&mut reader, MAX_FRAME_LEN).await?.context("connexion fermée")? {
        ServerMsg::Welcome { player_id, server_name, name, .. } => (player_id, server_name, name),
        ServerMsg::Rejected { reason } => bail!("refusé : {reason}"),
        other => bail!("réponse inattendue : {other:?}"),
    };
    if remember && expected.is_none() {
        known::remember(server, &link.fingerprint)?;
        println!(
            "Nouveau serveur : empreinte {} retenue dans {}",
            leonx_net::to_hex(&link.fingerprint),
            known::path().display()
        );
    }

    // Envoi : positions en datagrammes (non fiables), le reste sur le flux.
    let (out, mut rx) = mpsc::unbounded_channel::<ClientMsg>();
    let out_conn = conn.clone();
    tokio::spawn(async move {
        let mut seq = 0u64;
        while let Some(msg) = rx.recv().await {
            if client_unreliable(&msg) && out_conn.max_datagram_size().is_some() {
                seq += 1;
                let _ = out_conn.send_datagram(encode_datagram(seq, &msg));
            } else if write_msg(&mut writer, &msg).await.is_err() {
                break;
            }
        }
    });

    // Réception : flux et datagrammes dans une seule file.
    let (in_tx, incoming) = mpsc::unbounded_channel::<ServerMsg>();
    let dgram_tx = in_tx.clone();
    let stream_conn = conn.clone();
    tokio::spawn(async move {
        while let Ok(Some(msg)) = read_msg::<ServerMsg, _>(&mut reader, MAX_FRAME_LEN).await {
            if in_tx.send(msg).is_err() {
                break;
            }
        }
        // Flux terminé : la connexion aussi (arrête la lecture des datagrammes).
        stream_conn.close(VarInt::from_u32(0), b"");
    });
    tokio::spawn(async move {
        while let Ok(bytes) = conn.read_datagram().await {
            if let Some((_, msg)) = decode_datagram::<ServerMsg>(&bytes) {
                if server_unreliable(&msg) && dgram_tx.send(msg).is_err() {
                    break;
                }
            }
        }
    });
    Ok(Session { incoming, out, player_id, server_name, link, name: given })
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let rt = tokio::runtime::Runtime::new()?;
    if args.bots > 0 || !args.fenetre {
        return rt.block_on(async_main(args));
    }
    // Fenêtre : elle tient le fil principal (exigé par Windows et macOS), le
    // client tourne à côté.
    let shared = Arc::new(Mutex::new(window::Shared::default()));
    let (tx, rx) = mpsc::unbounded_channel();
    // Avec un compte, le serveur donne le nom du compte comme pseudo.
    let shown = account::load(&args.profile).filter(|s| !s.account.is_empty()).map(|s| s.name).unwrap_or_else(|| args.name.clone());
    let title = format!("LEONX — {shown}");
    let game_shared = shared.clone();
    let client = std::thread::spawn(move || {
        let r = rt.block_on(async_main_window(args, game::Window { shared: game_shared.clone(), rx }));
        game_shared.lock().unwrap().closed = true;
        r
    });
    let shown = window::run(&title, shared, tx);
    let r = client.join().map_err(|_| anyhow::anyhow!("le client s'est arrêté brutalement"))?;
    shown.and(r)
}

async fn async_main_window(args: Args, window: game::Window) -> anyhow::Result<()> {
    init_logs();
    let identity = identity::load_or_create(&args.profile)?;
    let (url, ticket) = account_ticket(&args, &identity);
    let acc = game::AccountCtx { profile: args.profile.clone(), url, ticket };
    game::run(&args.server, &args.name, &identity, args.password.as_deref(), args.audio, acc, Some(window)).await
}

fn init_logs() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,wasmtime=warn,cranelift=warn".into()),
        )
        .without_time()
        .with_target(false)
        .init();
}

async fn async_main(args: Args) -> anyhow::Result<()> {
    if args.bots > 0 {
        run_bots(&args).await
    } else {
        init_logs();
        let identity = identity::load_or_create(&args.profile)?;
        let (url, ticket) = account_ticket(&args, &identity);
        let acc = game::AccountCtx { profile: args.profile.clone(), url, ticket };
        game::run(&args.server, &args.name, &identity, args.password.as_deref(), args.audio, acc, None).await
    }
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

async fn run_bots(args: &Args) -> anyhow::Result<()> {
    let mut tasks = Vec::new();
    // Connexions ouvertes, fermées proprement à l'arrêt (sinon le serveur
    // attendrait la fin du délai d'inactivité pour voir les bots partir).
    let links: Arc<Mutex<Vec<Arc<ClientConnection>>>> = Arc::default();
    for i in 0..args.bots {
        let server = args.server.clone();
        let name = format!("{}{}", args.name, i + 1);
        let password = args.password.clone();
        let links = links.clone();
        tasks.push(tokio::spawn(async move {
            // Chaque bot a sa propre identité, jetable.
            let identity = Identity::generate();
            let Session { mut incoming, out, link, .. } = match connect(&server, &name, &identity, password.as_deref(), false, None).await {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("{name} : {e:#}");
                    return;
                }
            };
            let center = Arc::new(Mutex::new(Vec3::new((i % 10) as f32 * 30.0, (i / 10) as f32 * 30.0, 0.0)));
            spawn_walker(out, center.clone(), i as f32);
            links.lock().unwrap().push(link);
            while let Some(msg) = incoming.recv().await {
                match msg {
                    ServerMsg::Teleport { pos } => *center.lock().unwrap() = pos,
                    ServerMsg::Kicked { .. } => break,
                    _ => {}
                }
            }
        }));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    println!("{} bots lancés. Ctrl+C pour arrêter.", args.bots);
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            let links = std::mem::take(&mut *links.lock().unwrap());
            for link in &links {
                link.connection.close(VarInt::from_u32(0), b"au revoir");
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        _ = async { for t in tasks { let _ = t.await; } } => println!("tous les bots ont été déconnectés"),
    }
    Ok(())
}
