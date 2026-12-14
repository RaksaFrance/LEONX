//! Launcher LEONX.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod account;

use leonx_ui::fonts;

use eframe::egui::{self, Color32, RichText};
use leonx_profile::account as acc;
use serde::{Deserialize, Serialize};
use leonx_protocol::{ServerInfo, DEFAULT_PORT, PROTOCOL_VERSION};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const APP_NAME: &str = "LEONX";

/// Options de la ligne de commande.
#[derive(Default)]
struct Args {
    /// Profil d'identité (`identity-<profil>.key`), transmis au client.
    profile: String,
    /// Autre fichier de réglages que `%APPDATA%\LEONX\launcher.json`.
    settings: Option<PathBuf>,
    /// Ouvrir la fenêtre « Compte LEONX » au démarrage.
    account: bool,
    /// Capture d'écran (PNG) puis fermeture : pour vérifier l'affichage.
    capture: Option<PathBuf>,
}

fn args() -> Args {
    let mut a = Args { profile: "default".into(), ..Default::default() };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--profile" => a.profile = it.next().unwrap_or_default(),
            "--settings" => a.settings = it.next().map(PathBuf::from),
            "--compte" => a.account = true,
            "--capture" => a.capture = it.next().map(PathBuf::from),
            _ => eprintln!("option inconnue : {arg} (--profile <nom>, --settings <fichier>, --compte, --capture <png>)"),
        }
    }
    a
}

fn main() -> eframe::Result<()> {
    let args = args();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(APP_NAME)
            .with_inner_size([960.0, 600.0])
            .with_min_inner_size([640.0, 400.0]),
        ..Default::default()
    };
    eframe::run_native(APP_NAME, options, Box::new(|cc| Ok(Box::new(Launcher::new(cc, args)))))
}

#[derive(Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    name: String,
    servers: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self { name: "Joueur".into(), servers: vec![format!("127.0.0.1:{DEFAULT_PORT}")] }
    }
}

fn default_settings_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(APP_NAME).join("launcher.json")
}

impl Settings {
    fn load(path: &std::path::Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save(&self, path: &std::path::Path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }
}

enum Status {
    Loading,
    Online { info: ServerInfo, ping: Duration },
    Offline(String),
}

struct Launcher {
    settings: Settings,
    statuses: HashMap<String, Status>,
    selected: Option<String>,
    new_address: String,
    /// Mot de passe du serveur sélectionné (jamais enregistré sur le disque).
    password: String,
    message: Option<(String, bool)>,
    tx: mpsc::Sender<(String, Status)>,
    rx: mpsc::Receiver<(String, Status)>,
    settings_path: PathBuf,
    profile: String,
    account: account::Panel,
    acc_tx: mpsc::Sender<account::Done>,
    acc_rx: mpsc::Receiver<account::Done>,
    capture: Option<(PathBuf, Instant, bool)>,
    /// Polices du système en secours (symboles, autres écritures).
    fonts: fonts::Fallbacks,
}

impl Launcher {
    fn new(cc: &eframe::CreationContext<'_>, args: Args) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        let mut fonts = fonts::Fallbacks::default();
        fonts.install(&cc.egui_ctx);
        let (tx, rx) = mpsc::channel();
        let (acc_tx, acc_rx) = mpsc::channel();
        let settings_path = args.settings.unwrap_or_else(default_settings_path);
        let saved = acc::load(&args.profile);
        let mut app = Self {
            settings: Settings::load(&settings_path),
            settings_path,
            account: account::Panel::new(saved.as_ref().map(|s| s.url.clone()).unwrap_or_default(), saved),
            profile: args.profile,
            acc_tx,
            acc_rx,
            capture: args.capture.map(|p| (p, Instant::now(), false)),
            fonts,
            statuses: HashMap::new(),
            selected: None,
            new_address: String::new(),
            password: String::new(),
            message: None,
            tx,
            rx,
        };
        app.selected = app.settings.servers.first().cloned();
        if args.account {
            app.open_account(&cc.egui_ctx);
        }
        for addr in app.settings.servers.clone() {
            app.refresh(&cc.egui_ctx, &addr);
        }
        app
    }

    /// Interroge `http://hôte:(port+1)/info.json` dans un thread.
    fn refresh(&mut self, ctx: &egui::Context, addr: &str) {
        self.statuses.insert(addr.to_string(), Status::Loading);
        let (tx, ctx, addr) = (self.tx.clone(), ctx.clone(), addr.to_string());
        std::thread::spawn(move || {
            let status = query(&addr);
            let _ = tx.send((addr, status));
            ctx.request_repaint();
        });
    }

    /// Exécute une demande de la fenêtre « Compte » dans un thread.
    fn account_op(&mut self, ctx: &egui::Context, op: account::Op) {
        let (tx, ctx, url, profile) = (self.acc_tx.clone(), ctx.clone(), self.account.url.clone(), self.profile.clone());
        std::thread::spawn(move || {
            let _ = tx.send(account::run(op, &url, &profile));
            ctx.request_repaint();
        });
    }

    fn open_account(&mut self, ctx: &egui::Context) {
        if self.account.url.is_empty() {
            // Le service annoncé par le serveur sélectionné.
            if let Some(Status::Online { info, .. }) = self.selected.as_ref().and_then(|a| self.statuses.get(a)) {
                self.account.url = info.accounts_url.clone();
            }
        }
        self.account.open = true;
        if !self.account.url.is_empty() && !self.account.busy {
            self.account.busy = true;
            self.account_op(ctx, account::Op::Refresh);
        }
    }

    fn connect(&mut self, addr: &str) {
        let exe = if cfg!(windows) { "leonx-client.exe" } else { "leonx-client" };
        let client = std::env::current_exe().map(|p| p.with_file_name(exe)).unwrap_or_else(|_| exe.into());
        let mut cmd = std::process::Command::new(&client);
        cmd.args(["--server", addr, "--name", &self.settings.name, "--profile", &self.profile]);
        if !self.account.url.trim().is_empty() {
            cmd.args(["--comptes", self.account.url.trim()]);
        }
        if !self.password.is_empty() {
            cmd.args(["--password", &self.password]);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
            cmd.creation_flags(CREATE_NEW_CONSOLE);
        }
        self.message = Some(match cmd.spawn() {
            Ok(_) => (format!("Client lancé vers {addr}"), false),
            Err(e) => (format!("Impossible de lancer {} : {e}", client.display()), true),
        });
    }
}

impl Launcher {
    /// `--capture` : une image une fois l'affichage posé (serveurs lus,
    /// compte lu), puis fermeture.
    fn capture_frame(&mut self, ctx: &egui::Context) {
        let Some((path, start, sent)) = self.capture.clone() else { return };
        let loading = self.statuses.values().any(|s| matches!(s, Status::Loading)) || self.account.busy;
        if !sent && start.elapsed() > Duration::from_millis(800) && (!loading || start.elapsed() > Duration::from_secs(8)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
            self.capture = Some((path.clone(), start, true));
        }
        let shot = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(img) = shot {
            let [w, h] = img.size;
            let rgba: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_array()).collect();
            match image::RgbaImage::from_raw(w as u32, h as u32, rgba).map(|i| i.save(&path)) {
                Some(Ok(())) => println!("capture écrite : {} ({w} × {h})", path.display()),
                _ => eprintln!("capture impossible : {}", path.display()),
            }
            self.capture = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint_after(Duration::from_millis(50));
    }
}

/// Pastille d'état d'un serveur : couleur, pleine ou non, et explication.
fn dot_style(status: Option<&Status>) -> (Color32, bool, String) {
    match status {
        Some(Status::Online { info, .. }) if info.protocol != PROTOCOL_VERSION => {
            (Color32::from_rgb(240, 150, 60), true, format!("en ligne, protocole incompatible ({})", info.protocol))
        }
        Some(Status::Online { .. }) => (Color32::from_rgb(90, 210, 110), true, "en ligne".into()),
        Some(Status::Loading) => (Color32::from_rgb(230, 200, 80), false, "interrogation du serveur…".into()),
        Some(Status::Offline(e)) => (Color32::from_rgb(220, 90, 90), false, format!("hors ligne : {e}")),
        None => (Color32::GRAY, false, "pas encore interrogé".into()),
    }
}

/// Dessine la pastille (un vrai rond : la police n'a pas « ● »).
fn status_dot(ui: &mut egui::Ui, status: Option<&Status>) {
    let (color, filled, tip) = dot_style(status);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
    let painter = ui.painter();
    if filled {
        painter.circle_filled(rect.center(), 4.5, color);
    } else {
        painter.circle_stroke(rect.center(), 4.0, egui::Stroke::new(1.5_f32, color));
    }
    resp.on_hover_text(tip);
}

fn query(addr: &str) -> Status {
    let Some((host, port)) = addr.rsplit_once(':') else {
        return Status::Offline("adresse attendue : hôte:port".into());
    };
    let Ok(port) = port.parse::<u16>() else {
        return Status::Offline("port invalide".into());
    };
    let url = format!("http://{host}:{}/info.json", port.wrapping_add(1));
    let start = Instant::now();
    match ureq::get(&url).timeout(Duration::from_secs(3)).call() {
        Ok(resp) => match resp.into_json::<ServerInfo>() {
            Ok(info) => Status::Online { info, ping: start.elapsed() },
            Err(e) => Status::Offline(format!("réponse invalide : {e}")),
        },
        Err(e) => Status::Offline(e.to_string()),
    }
}

impl eframe::App for Launcher {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok((addr, status)) = self.rx.try_recv() {
            // Le service de comptes annoncé par le serveur sélectionné, si
            // le joueur n'en a pas encore.
            if let Status::Online { info, .. } = &status {
                if self.account.url.is_empty() && !info.accounts_url.is_empty() && self.selected.as_deref() == Some(addr.as_str()) {
                    self.account.url = info.accounts_url.clone();
                    if self.account.open && !self.account.busy {
                        self.account.busy = true;
                        self.account_op(ctx, account::Op::Refresh);
                    }
                }
            }
            // Un nom de serveur en chinois, coréen… : la police qu'il faut.
            let text = match &status {
                Status::Online { info, .. } => format!("{} {}", info.name, info.resources.join(" ")),
                Status::Offline(e) => e.clone(),
                Status::Loading => String::new(),
            };
            self.fonts.ensure(ctx, &text);
            self.statuses.insert(addr, status);
        }
        while let Ok(done) = self.acc_rx.try_recv() {
            if let account::Done::Error(e) = &done {
                self.fonts.ensure(ctx, e);
            }
            self.account.apply(done);
        }
        if let Some(op) = self.account.show(ctx) {
            self.account_op(ctx, op);
        }
        self.capture_frame(ctx);

        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading(RichText::new(APP_NAME).strong().color(Color32::from_rgb(255, 120, 200)));
                ui.separator();
                ui.label("Pseudo :");
                match &self.account.account {
                    // Avec un compte, les serveurs prennent son nom.
                    Some(a) => {
                        ui.label(RichText::new(&a.name).strong().color(Color32::LIGHT_GREEN))
                            .on_hover_text("Le nom de votre compte LEONX : c'est votre pseudo sur les serveurs. Le pseudo libre ne sert que sans compte.");
                    }
                    None => {
                        if ui.add(egui::TextEdit::singleline(&mut self.settings.name).desired_width(160.0)).lost_focus() {
                            self.settings.save(&self.settings_path);
                        }
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Tout rafraîchir").clicked() {
                        for addr in self.settings.servers.clone() {
                            self.refresh(ctx, &addr);
                        }
                    }
                    ui.separator();
                    let label = match &self.account.account {
                        Some(a) => RichText::new(format!("Compte : {}", a.name)).color(Color32::LIGHT_GREEN),
                        None => RichText::new("Sans compte LEONX").color(Color32::GRAY),
                    };
                    if ui.button(label).on_hover_text("Créer un compte, lier ce PC, gérer vos PC").clicked() {
                        self.open_account(ctx);
                    }
                });
            });
            ui.add_space(6.0);
        });

        egui::TopBottomPanel::bottom("bottom").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Jeu : GTA VI PC introuvable — mode client de test (sans le jeu)")
                        .color(Color32::from_rgb(230, 180, 80)),
                );
                if let Some((msg, is_err)) = &self.message {
                    ui.separator();
                    ui.label(RichText::new(msg).color(if *is_err { Color32::LIGHT_RED } else { Color32::LIGHT_GREEN }));
                }
            });
        });

        egui::SidePanel::left("servers").resizable(true).default_width(320.0).show(ctx, |ui| {
            ui.heading("Serveurs");
            ui.horizontal(|ui| {
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.new_address).hint_text("hôte:port").desired_width(200.0),
                );
                let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if (ui.button("Ajouter").clicked() || enter) && !self.new_address.trim().is_empty() {
                    let addr = self.new_address.trim().to_string();
                    if !self.settings.servers.contains(&addr) {
                        self.settings.servers.push(addr.clone());
                        self.settings.save(&self.settings_path);
                    }
                    self.refresh(ctx, &addr);
                    self.selected = Some(addr);
                    self.new_address.clear();
                }
            });
            ui.separator();
            egui::ScrollArea::vertical().show(ui, |ui| {
                for addr in self.settings.servers.clone() {
                    let status = self.statuses.get(&addr);
                    let label = match status {
                        Some(Status::Online { info, ping }) => {
                            format!("{}  {}/{}  {} ms", info.name, info.players, info.max_players, ping.as_millis())
                        }
                        _ => addr.clone(),
                    };
                    let selected = self.selected.as_deref() == Some(addr.as_str());
                    let clicked = ui
                        .horizontal(|ui| {
                            status_dot(ui, status);
                            ui.selectable_label(selected, label).clicked()
                        })
                        .inner;
                    if clicked {
                        self.selected = Some(addr.clone());
                        self.password.clear();
                    }
                }
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            let Some(addr) = self.selected.clone() else {
                ui.label("Ajoutez ou sélectionnez un serveur.");
                return;
            };
            ui.heading(&addr);
            ui.add_space(8.0);
            let mut can_connect = false;
            let mut open_account = false;
            match self.statuses.get(&addr) {
                Some(Status::Online { info, ping }) => {
                    ui.label(RichText::new(&info.name).size(20.0));
                    ui.label(format!("Joueurs : {} / {}", info.players, info.max_players));
                    ui.label(format!("Ping HTTP : {} ms", ping.as_millis()));
                    ui.label(format!("Version serveur : {}", info.version));
                    ui.label(format!("Resources : {}", info.resources.join(", ")));
                    if info.fingerprint.len() >= 16 {
                        // Le client vérifie la vraie empreinte à la connexion (chiffrée) ;
                        // celle-ci, lue en HTTP, sert seulement à la comparer avec l'admin.
                        ui.label(format!("Empreinte : {}…", &info.fingerprint[..16]))
                            .on_hover_text(&info.fingerprint);
                    }
                    if info.protocol != PROTOCOL_VERSION {
                        ui.colored_label(
                            Color32::LIGHT_RED,
                            format!("Protocole incompatible (serveur {}, launcher {PROTOCOL_VERSION})", info.protocol),
                        );
                    } else {
                        can_connect = true;
                    }
                    if info.accounts_required && self.account.account.is_none() {
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.colored_label(Color32::from_rgb(240, 190, 80), "Ce serveur exige un compte LEONX.");
                            open_account = ui.button("Compte LEONX…").clicked();
                        });
                        can_connect = false;
                    } else if self.account.account.is_none() && !info.accounts_url.is_empty() {
                        ui.label(RichText::new("Comptes LEONX acceptés : votre personnage vous suit d'un PC à l'autre.").small().color(Color32::GRAY));
                    }
                    if info.password {
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.label("Mot de passe :");
                            ui.add(egui::TextEdit::singleline(&mut self.password).password(true).desired_width(160.0));
                        });
                        can_connect &= !self.password.is_empty();
                    }
                }
                Some(Status::Loading) => {
                    ui.spinner();
                }
                Some(Status::Offline(e)) => {
                    ui.colored_label(Color32::LIGHT_RED, format!("Hors ligne : {e}"));
                }
                None => {}
            }
            if open_account {
                self.open_account(ctx);
            }
            ui.add_space(16.0);
            ui.horizontal(|ui| {
                let connect = egui::Button::new(RichText::new("Se connecter").size(18.0));
                if ui.add_enabled(can_connect, connect).clicked() {
                    self.connect(&addr);
                }
                if ui.button("Rafraîchir").clicked() {
                    self.refresh(ctx, &addr);
                }
                if ui.button("Retirer").clicked() {
                    self.settings.servers.retain(|s| s != &addr);
                    self.settings.save(&self.settings_path);
                    self.selected = self.settings.servers.first().cloned();
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(protocol: u32) -> ServerInfo {
        ServerInfo { name: "S".into(), max_players: 32, protocol, ..Default::default() }
    }

    #[test]
    fn dots() {
        let online = Status::Online { info: info(PROTOCOL_VERSION), ping: Duration::ZERO };
        let old = Status::Online { info: info(1), ping: Duration::ZERO };
        let (green, full, _) = dot_style(Some(&online));
        let (orange, _, tip) = dot_style(Some(&old));
        let (red, hollow, err) = dot_style(Some(&Status::Offline("refusé".into())));
        assert!(full && !hollow);
        assert!(green != orange && orange != red && green != red);
        assert!(tip.contains("incompatible") && err.contains("refusé"));
    }

    /// Chaque caractère des textes du launcher existe dans sa police
    /// (sinon egui dessine un carré).
    #[test]
    fn every_glyph_is_in_the_font() {
        let ctx = egui::Context::default();
        let _ = ctx.run(Default::default(), |_| {});
        let sources = [include_str!("main.rs"), include_str!("account.rs")];
        let mut missing = std::collections::BTreeSet::new();
        for src in sources {
            for line in src.lines().filter(|l| !l.trim_start().starts_with("//")) {
                // Seulement le texte entre guillemets : ce qui s'affiche.
                for (i, part) in line.split('"').enumerate() {
                    if i % 2 == 1 {
                        for c in part.chars().filter(|c| !c.is_ascii()) {
                            if !ctx.fonts(|f| f.has_glyph(&egui::FontId::proportional(14.0), c)) {
                                missing.insert(c);
                            }
                        }
                    }
                }
            }
        }
        assert!(missing.is_empty(), "absents de la police : {missing:?}");
    }
}
