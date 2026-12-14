//! Fenêtre du client de test (`--fenetre`) : les panneaux d'interface des
//! scripts dessinés pour de vrai (avec [`leonx_ui::draw`]), au-dessus d'un
//! fond qui tient la place de l'image du jeu.
//!
//! La fenêtre ne fait que dessiner et écouter : clics, saisies et Échap
//! repartent vers la boucle du client, qui les applique comme `!clic`,
//! `!saisir` et `!echap`. La boucle publie ici les panneaux à chaque
//! changement, avec le contenu des images streamées qu'ils montrent.

use eframe::egui;
use leonx_ui::draw::{Action, Painter};
use leonx_ui::View;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

/// Ce que la boucle du client montre à la fenêtre.
#[derive(Default)]
pub struct Shared {
    pub version: u64,
    pub views: Vec<View>,
    /// Images streamées montrées par les panneaux : (resource, nom) → contenu.
    pub images: HashMap<(String, String), Vec<u8>>,
    /// Capture d'écran demandée (`!capture`) : où l'écrire.
    pub capture: Option<PathBuf>,
    /// Le client s'arrête : fermer la fenêtre.
    pub closed: bool,
    /// Ligne d'état en bas de la fenêtre (serveur, pseudo, position).
    pub status: String,
    /// Messages du chat (les [`crate::chat::KEPT`] derniers).
    pub chat: Vec<crate::chat::Line>,
    /// `!chat …` : actions sur le chat, comme au clavier.
    pub chat_commands: Vec<crate::chat::Command>,
}

impl Shared {
    pub fn push_chat(&mut self, from: Option<String>, text: String, kind: crate::chat::Kind) {
        self.chat.push(crate::chat::Line { from, text, kind, at: Instant::now() });
        if self.chat.len() > crate::chat::KEPT {
            self.chat.remove(0);
        }
    }
}

/// Ce que la fenêtre renvoie à la boucle du client.
#[derive(Debug)]
pub enum WinMsg {
    Action(Action),
    /// Ligne envoyée depuis le chat (comme une ligne du terminal).
    Chat(String),
    /// Le joueur a fermé la fenêtre.
    Closed,
}

struct App {
    shared: Arc<Mutex<Shared>>,
    tx: UnboundedSender<WinMsg>,
    painter: Painter,
    version: u64,
    views: Vec<View>,
    capture: Option<PathBuf>,
    chat: crate::chat::ChatBox,
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let (status, images, chat) = {
            let mut s = self.shared.lock().unwrap();
            if s.closed {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            if s.version != self.version {
                self.version = s.version;
                self.views = s.views.clone();
            }
            if let Some(path) = s.capture.take() {
                self.capture = Some(path);
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
            }
            for c in s.chat_commands.drain(..) {
                self.chat.command(c);
            }
            (s.status.clone(), s.images.clone(), s.chat.clone())
        };
        // La place du jeu : un fond sombre, et l'état du client.
        egui::CentralPanel::default().frame(egui::Frame::new().fill(egui::Color32::from_rgb(38, 52, 64)).inner_margin(8.0)).show(ctx, |ui| {
            ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                ui.label(egui::RichText::new(&status).color(egui::Color32::from_gray(170)).small());
            });
        });
        self.painter.ensure_text(ctx, &status);
        let mut chat_text: String = chat.iter().map(|l| format!("{} {}\n", l.from.as_deref().unwrap_or(""), l.text)).collect();
        chat_text.push_str(self.chat.draft());
        self.painter.ensure_text(ctx, &chat_text);
        // Le chat d'abord : ouvert, Échap est pour lui, pas pour le menu.
        if let Some(line) = self.chat.show(ctx, &chat, leonx_ui::draw::has_focus(&self.views), Instant::now()) {
            let _ = self.tx.send(WinMsg::Chat(line));
        }
        let load = |r: &str, n: &str| images.get(&(r.to_string(), n.to_string())).cloned();
        for a in self.painter.draw(ctx, &self.views, &load) {
            let _ = self.tx.send(WinMsg::Action(a));
        }
        // Capture : l'image arrive quelques images plus tard.
        let shot = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some((img, path)) = shot.and_then(|img| self.capture.take().map(|p| (img, p))) {
            let [w, h] = img.size;
            let rgba: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_array()).collect();
            match image::RgbaImage::from_raw(w as u32, h as u32, rgba).map(|i| i.save(&path)) {
                Some(Ok(())) => println!("[ui] capture écrite : {} ({w} × {h})", path.display()),
                Some(Err(e)) => println!("[ui] capture impossible : {e}"),
                None => println!("[ui] capture impossible : image invalide"),
            }
        }
        ctx.request_repaint_after(Duration::from_millis(50));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let _ = self.tx.send(WinMsg::Closed);
    }
}

/// Ouvre la fenêtre et la garde jusqu'à sa fermeture (sur le fil principal).
pub fn run(title: &str, shared: Arc<Mutex<Shared>>, tx: UnboundedSender<WinMsg>) -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title(title).with_inner_size([1280.0, 720.0]),
        ..Default::default()
    };
    let app = App { shared, tx, painter: Painter::with_system_fonts(), version: u64::MAX, views: Vec::new(), capture: None, chat: Default::default() };
    eframe::run_native(title, options, Box::new(|_cc| Ok(Box::new(app)))).map_err(|e| anyhow::anyhow!("fenêtre : {e}"))
}
