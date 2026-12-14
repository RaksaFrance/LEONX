//! Chat de la fenêtre du client (`--fenetre`), en bas à gauche.
//!
//! - Les messages reçus restent [`SHOWN_FOR`] puis s'effacent ; chat ouvert,
//!   on voit [`OPEN_LINES`] lignes à la fois et on remonte dans les
//!   [`KEPT`] derniers messages (molette, Page préc. / Page suiv.). La liste
//!   reste collée en bas quand un message arrive, sauf si on relit plus
//!   haut : « Revenir en bas » apparaît alors.
//! - **T** ou **Entrée** ouvre la saisie (pas quand un menu a le focus),
//!   **Entrée** envoie, **Échap** ferme sans envoyer (sans fermer le menu
//!   derrière), **↑ / ↓** rappellent les lignes déjà envoyées.
//! - Une ligne envoyée repart vers la boucle du client comme une ligne du
//!   terminal : texte → chat, `/cmd` → commande.

use eframe::egui::{self, Align2, Color32, Key, Modifiers, RichText};
use std::time::{Duration, Instant};

/// Durée d'affichage d'un message, chat fermé (il s'efface pendant la
/// dernière seconde).
pub const SHOWN_FOR: Duration = Duration::from_secs(10);
/// Messages visibles chat fermé ; hauteur du chat ouvert, en lignes.
pub const CLOSED_LINES: usize = 6;
pub const OPEN_LINES: usize = 14;
const LINE_HEIGHT: f32 = 20.0;
/// Messages gardés.
pub const KEPT: usize = 100;
/// Longueur d'une ligne (le serveur coupe au-delà).
pub const MAX_LEN: usize = 256;
const HISTORY: usize = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Message d'un joueur.
    Player,
    /// Message du serveur ou d'un script (réponse à une commande, arrivée
    /// d'un joueur…).
    System,
}

#[derive(Debug, Clone)]
pub struct Line {
    pub from: Option<String>,
    pub text: String,
    pub kind: Kind,
    pub at: Instant,
}

/// Les messages à montrer, avec leur opacité (0 à 1). Ouvert : tous (on
/// les fait défiler).
pub fn visible(lines: &[Line], open: bool, now: Instant) -> Vec<(&Line, f32)> {
    let take = if open { KEPT } else { CLOSED_LINES };
    let start = lines.len().saturating_sub(take);
    lines[start..]
        .iter()
        .filter_map(|l| {
            if open {
                return Some((l, 1.0));
            }
            let age = now.saturating_duration_since(l.at);
            (age < SHOWN_FOR).then(|| (l, ((SHOWN_FOR - age).as_secs_f32()).min(1.0)))
        })
        .collect()
}

fn lines_ui(ui: &mut egui::Ui, shown: &[(&Line, f32)]) {
    for (l, alpha) in shown {
        let a = |c: Color32| c.gamma_multiply(*alpha);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            match l.kind {
                Kind::Player => {
                    ui.label(RichText::new(format!("{} :", l.from.as_deref().unwrap_or("?"))).strong().color(a(Color32::from_rgb(255, 140, 205))));
                    ui.label(RichText::new(&l.text).color(a(Color32::from_gray(235))));
                }
                Kind::System => {
                    ui.label(RichText::new(&l.text).color(a(Color32::from_rgb(235, 205, 120))));
                }
            }
        });
    }
}

/// La boîte de chat : ce qui dure d'une image à l'autre.
#[derive(Default)]
pub struct ChatBox {
    pub open: bool,
    input: String,
    history: Vec<String>,
    /// Position dans l'historique pendant ↑ / ↓ (None : ligne en cours).
    recall: Option<usize>,
    /// Où est le champ de saisie (pour les tests).
    pub input_rect: Option<egui::Rect>,
    /// Défilement à l'image précédente.
    pub scroll: Scroll,
    /// Position demandée pour l'image suivante (Page préc./suiv.).
    jump: Option<f32>,
    /// Aller tout en bas (ouverture, « Revenir en bas ») : gardé jusqu'à y être.
    to_bottom: bool,
}

/// Ce que fait le clavier, pour `!chat …` (client de test).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Open,
    Close,
    PageUp,
    PageDown,
}

/// Où en est le défilement du chat ouvert.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Scroll {
    /// Décalage depuis le haut, et son maximum (tout en bas).
    pub offset: f32,
    pub max: f32,
    /// Hauteur visible.
    pub page: f32,
}

impl Scroll {
    pub fn at_bottom(&self) -> bool {
        self.offset >= self.max - 2.0
    }
}

impl ChatBox {
    /// À appeler avant de dessiner les panneaux : Échap, quand le chat est
    /// ouvert, est pour lui. `menu` : un panneau a le focus. Renvoie la
    /// ligne envoyée.
    pub fn show(&mut self, ctx: &egui::Context, lines: &[Line], menu: bool, now: Instant) -> Option<String> {
        let mut sent = None;
        if self.open {
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                self.close();
            } else {
                let (up, down) = ctx.input_mut(|i| (i.consume_key(Modifiers::NONE, Key::PageUp), i.consume_key(Modifiers::NONE, Key::PageDown)));
                if up || down {
                    self.page(up);
                }
            }
        } else if !menu && !ctx.wants_keyboard_input() {
            let opened = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::T) || i.consume_key(Modifiers::NONE, Key::Enter));
            if opened {
                self.command(Command::Open);
                // Le « t » tapé pour ouvrir ne doit pas finir dans le champ.
                ctx.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Text(_))));
            }
        }
        let shown = visible(lines, self.open, now);
        if shown.is_empty() && !self.open {
            self.input_rect = None;
            return None;
        }
        egui::Area::new(egui::Id::new("leonx-chat")).anchor(Align2::LEFT_BOTTOM, egui::vec2(16.0, -64.0)).interactable(self.open).show(ctx, |ui| {
            let fill = if self.open { Color32::from_black_alpha(170) } else { Color32::from_black_alpha(90) };
            egui::Frame::new().fill(fill).corner_radius(6.0).inner_margin(8.0).show(ui, |ui| {
                ui.set_width(460.0);
                if self.open {
                    let mut area = egui::ScrollArea::vertical()
                        .id_salt("leonx-chat-lignes")
                        .max_height(OPEN_LINES as f32 * LINE_HEIGHT)
                        .auto_shrink([false, true])
                        // Coller en bas, sauf l'image où l'on saute ailleurs.
                        .stick_to_bottom(self.jump.is_none());
                    if let Some(y) = self.jump.take() {
                        area = area.vertical_scroll_offset(y);
                    }
                    let to_bottom = self.to_bottom;
                    let out = area.show(ui, |ui| {
                        lines_ui(ui, &shown);
                        if to_bottom {
                            ui.scroll_to_cursor_animation(Some(egui::Align::BOTTOM), egui::style::ScrollAnimation::none());
                        }
                    });
                    let max = (out.content_size.y - out.inner_rect.height()).max(0.0);
                    self.scroll = Scroll { offset: out.state.offset.y.min(max), max, page: out.inner_rect.height() };
                    if self.to_bottom && self.scroll.at_bottom() {
                        self.to_bottom = false;
                    }
                    if !self.scroll.at_bottom() {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Messages plus récents en bas").small().color(Color32::from_gray(160)));
                            if ui.small_button("Revenir en bas").clicked() {
                                self.to_bottom = true;
                            }
                        });
                    }
                } else {
                    lines_ui(ui, &shown);
                }
                if self.open {
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.input)
                            .char_limit(MAX_LEN)
                            .hint_text("message, ou /commande — Entrée envoie, Échap ferme")
                            .desired_width(f32::INFINITY),
                    );
                    self.input_rect = Some(r.rect);
                    if !r.has_focus() && !r.lost_focus() {
                        r.request_focus();
                    }
                    if r.has_focus() {
                        let (up, down) = ui.input_mut(|i| (i.consume_key(Modifiers::NONE, Key::ArrowUp), i.consume_key(Modifiers::NONE, Key::ArrowDown)));
                        if up || down {
                            self.recall_history(up);
                        }
                    }
                    if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        sent = self.send();
                    }
                }
            });
        });
        sent
    }

    /// Comme les touches T, Échap, Page préc. et Page suiv.
    pub fn command(&mut self, c: Command) {
        match c {
            Command::Open => {
                self.open = true;
                self.to_bottom = true;
            }
            Command::Close => self.close(),
            Command::PageUp | Command::PageDown if self.open => self.page(c == Command::PageUp),
            _ => {}
        }
    }

    fn page(&mut self, up: bool) {
        let page = (self.scroll.page * 0.8).max(LINE_HEIGHT);
        self.jump = Some(if up { (self.scroll.offset - page).max(0.0) } else { self.scroll.offset + page });
    }

    /// Ce qui est en cours de saisie.
    pub fn draft(&self) -> &str {
        &self.input
    }

    fn recall_history(&mut self, up: bool) {
        if self.history.is_empty() {
            return;
        }
        let last = self.history.len() - 1;
        self.recall = match (self.recall, up) {
            (None, true) => Some(last),
            (Some(i), true) => Some(i.saturating_sub(1)),
            (Some(i), false) if i < last => Some(i + 1),
            (_, false) => None,
        };
        self.input = self.recall.map(|i| self.history[i].clone()).unwrap_or_default();
    }

    fn send(&mut self) -> Option<String> {
        let line: String = self.input.trim().chars().filter(|c| !c.is_control()).take(MAX_LEN).collect();
        self.close();
        if line.is_empty() {
            return None;
        }
        if self.history.last() != Some(&line) {
            self.history.push(line.clone());
            if self.history.len() > HISTORY {
                self.history.remove(0);
            }
        }
        Some(line)
    }

    fn close(&mut self) {
        self.open = false;
        self.input.clear();
        self.recall = None;
        self.input_rect = None;
        self.jump = None;
        self.to_bottom = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Pos2, RawInput, Rect, Vec2};

    fn key(k: Key) -> Vec<Event> {
        let e = |pressed| Event::Key { key: k, physical_key: None, pressed, repeat: false, modifiers: Modifiers::NONE };
        vec![e(true), e(false)]
    }

    fn frame(ctx: &egui::Context, chat: &mut ChatBox, lines: &[Line], menu: bool, events: Vec<Event>) -> Option<String> {
        let input = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 720.0))), events, ..Default::default() };
        let mut sent = None;
        let _ = ctx.run(input, |ctx| sent = chat.show(ctx, lines, menu, Instant::now()));
        sent
    }

    fn type_line(ctx: &egui::Context, chat: &mut ChatBox, text: &str) -> Option<String> {
        frame(ctx, chat, &[], false, vec![Event::Text(text.into())]);
        frame(ctx, chat, &[], false, key(Key::Enter))
    }

    fn open(ctx: &egui::Context, chat: &mut ChatBox, with: Key) {
        let mut ev = key(with);
        if with == Key::T {
            ev.push(Event::Text("t".into()));
        }
        frame(ctx, chat, &[], false, ev);
        assert!(chat.open);
        frame(ctx, chat, &[], false, vec![]); // le champ prend le focus
    }

    #[test]
    fn t_opens_enter_sends() {
        let (ctx, mut chat) = (egui::Context::default(), ChatBox::default());
        open(&ctx, &mut chat, Key::T);
        assert_eq!(type_line(&ctx, &mut chat, "salut à tous"), Some("salut à tous".into()), "sans le « t » d'ouverture");
        assert!(!chat.open);
        open(&ctx, &mut chat, Key::Enter);
        assert_eq!(type_line(&ctx, &mut chat, "/me danse"), Some("/me danse".into()));
        // Ligne vide : rien n'est envoyé, le chat se ferme.
        open(&ctx, &mut chat, Key::Enter);
        assert_eq!(type_line(&ctx, &mut chat, "   "), None);
        assert!(!chat.open);
    }

    #[test]
    fn escape_and_menus() {
        let (ctx, mut chat) = (egui::Context::default(), ChatBox::default());
        // Un menu a le focus : T est pour lui.
        frame(&ctx, &mut chat, &[], true, key(Key::T));
        assert!(!chat.open);
        open(&ctx, &mut chat, Key::T);
        frame(&ctx, &mut chat, &[], false, vec![Event::Text("brouillon".into())]);
        // Échap ferme le chat sans envoyer, et le consomme (le menu ne le voit pas).
        let mut escape_left = true;
        let input = RawInput { events: key(Key::Escape), ..Default::default() };
        let _ = ctx.run(input, |ctx| {
            assert_eq!(chat.show(ctx, &[], true, Instant::now()), None);
            escape_left = ctx.input(|i| i.key_pressed(Key::Escape));
        });
        assert!(!chat.open && !escape_left);
        open(&ctx, &mut chat, Key::Enter);
        assert_eq!(type_line(&ctx, &mut chat, ""), None, "le brouillon est oublié");
    }

    #[test]
    fn history() {
        let (ctx, mut chat) = (egui::Context::default(), ChatBox::default());
        for m in ["un", "deux"] {
            open(&ctx, &mut chat, Key::Enter);
            type_line(&ctx, &mut chat, m);
        }
        open(&ctx, &mut chat, Key::Enter);
        frame(&ctx, &mut chat, &[], false, key(Key::ArrowUp));
        frame(&ctx, &mut chat, &[], false, key(Key::ArrowUp));
        assert_eq!(frame(&ctx, &mut chat, &[], false, key(Key::Enter)), Some("un".into()));
        open(&ctx, &mut chat, Key::Enter);
        frame(&ctx, &mut chat, &[], false, key(Key::ArrowUp));
        frame(&ctx, &mut chat, &[], false, key(Key::ArrowDown));
        assert_eq!(frame(&ctx, &mut chat, &[], false, key(Key::Enter)), None, "↓ revient à la ligne vide");
    }

    #[test]
    fn old_lines_fade() {
        let now = Instant::now();
        let line = |secs: u64, t: &str| Line { from: None, text: t.into(), kind: Kind::System, at: now - Duration::from_secs(secs) };
        let mut lines: Vec<Line> = vec![line(30, "vieux"), line(5, "récent"), line(0, "neuf")];
        let shown: Vec<&str> = visible(&lines, false, now).iter().map(|(l, _)| l.text.as_str()).collect();
        assert_eq!(shown, ["récent", "neuf"]);
        let fading = visible(&[line(9, "x")], false, now + Duration::from_millis(500))[0].1;
        assert!(fading > 0.4 && fading < 0.6, "{fading}");
        assert_eq!(visible(&lines, true, now).len(), 3, "ouvert : tout l'historique récent");
        lines.extend((0..20).map(|i| line(0, &format!("m{i}"))));
        assert_eq!(visible(&lines, false, now).len(), CLOSED_LINES);
        assert_eq!(visible(&lines, true, now).len(), 23, "ouvert : tout, on fait défiler");
    }

    fn many(n: usize) -> Vec<Line> {
        let now = Instant::now();
        (0..n).map(|i| Line { from: Some("Boris".into()), text: format!("message {i}"), kind: Kind::Player, at: now }).collect()
    }

    fn frame_with(ctx: &egui::Context, chat: &mut ChatBox, lines: &[Line], events: Vec<Event>) {
        let input = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 720.0))), events, ..Default::default() };
        let _ = ctx.run(input, |ctx| {
            chat.show(ctx, lines, false, Instant::now());
        });
    }

    #[test]
    fn scrolling() {
        let (ctx, mut chat) = (egui::Context::default(), ChatBox::default());
        let mut lines = many(60);
        frame_with(&ctx, &mut chat, &lines, key(Key::Enter));
        for _ in 0..3 {
            frame_with(&ctx, &mut chat, &lines, vec![]);
        }
        let s = chat.scroll;
        assert!(s.max > 0.0, "60 messages dépassent la hauteur : {s:?}");
        assert!(s.at_bottom(), "on ouvre en bas : {s:?}");
        // Page préc. : on remonte ; un message qui arrive ne fait pas redescendre.
        frame_with(&ctx, &mut chat, &lines, key(Key::PageUp));
        frame_with(&ctx, &mut chat, &lines, vec![]);
        let up = chat.scroll;
        assert!(up.offset < s.offset - 100.0, "{up:?}");
        lines.push(many(1).remove(0));
        frame_with(&ctx, &mut chat, &lines, vec![]);
        frame_with(&ctx, &mut chat, &lines, vec![]);
        assert!((chat.scroll.offset - up.offset).abs() < 1.0 && !chat.scroll.at_bottom(), "{:?}", chat.scroll);
        // La molette remonte aussi (pointeur sur le chat).
        let pos = chat.input_rect.unwrap().center() - Vec2::new(0.0, 60.0);
        frame_with(&ctx, &mut chat, &lines, vec![Event::PointerMoved(pos)]);
        let before = chat.scroll.offset;
        let wheel = Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta: Vec2::new(0.0, 120.0), modifiers: Modifiers::NONE };
        for _ in 0..5 {
            frame_with(&ctx, &mut chat, &lines, vec![wheel.clone()]);
        }
        assert!(chat.scroll.offset < before, "molette : {before} → {:?}", chat.scroll);
        // Page suiv. jusqu'en bas, puis un message arrive : on reste en bas.
        for _ in 0..30 {
            frame_with(&ctx, &mut chat, &lines, key(Key::PageDown));
        }
        frame_with(&ctx, &mut chat, &lines, vec![]);
        assert!(chat.scroll.at_bottom(), "{:?}", chat.scroll);
        lines.extend(many(3));
        for _ in 0..2 {
            frame_with(&ctx, &mut chat, &lines, vec![]);
        }
        assert!(chat.scroll.at_bottom(), "collé en bas : {:?}", chat.scroll);
        // Remonter, fermer, rouvrir : on repart du bas.
        frame_with(&ctx, &mut chat, &lines, key(Key::PageUp));
        frame_with(&ctx, &mut chat, &lines, key(Key::Escape));
        frame_with(&ctx, &mut chat, &lines, key(Key::Enter));
        for _ in 0..2 {
            frame_with(&ctx, &mut chat, &lines, vec![]);
        }
        assert!(chat.scroll.at_bottom(), "{:?}", chat.scroll);
    }
}
