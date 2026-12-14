//! Rendu graphique des panneaux avec egui.
//!
//! Le même code dessine les panneaux dans la fenêtre du client de test et,
//! demain, dans la surcouche du jeu : il ne dépend que d'un contexte egui
//! (n'importe quel moteur de rendu d'egui convient : OpenGL, wgpu, Direct3D).
//!
//! - Chaque panneau est une zone ancrée à un bord ou un coin de l'écran (ou
//!   au centre), dans un cadre sombre translucide.
//! - Seul le panneau qui a le focus réagit à la souris et au clavier ; les
//!   autres (HUD, menus en dessous) sont dessinés mais inertes.
//! - **Échap** ferme toujours le panneau qui a le focus.
//! - Le dessin ne modifie rien : il renvoie des [`Action`] (clic, saisie,
//!   Échap), que le client applique à son [`crate::Ui`] (puis prévient la
//!   resource), exactement comme le clavier du client de test.
//! - Les images sont des fichiers streamés, décodées une fois (png, jpg,
//!   2048 × 2048 au plus) et gardées en texture tant qu'on les affiche.

use crate::{Anchor, Node, TextStyle, View};
use egui::{Align2, Color32, Context, Id, Order, Rect, RichText, TextureHandle, Vec2};
use std::collections::{HashMap, HashSet};

/// Taille maximale d'une image (de chaque côté), en pixels.
pub const MAX_IMAGE_SIDE: u32 = 2048;
/// Largeur maximale d'un panneau, en points.
pub const PANEL_WIDTH: f32 = 380.0;
/// Hauteur d'un bouton, en points.
pub const BUTTON_HEIGHT: f32 = 26.0;
/// Marge entre un panneau et le bord de l'écran, en points.
pub const MARGIN: f32 = 16.0;

/// Ce que le joueur a fait pendant une image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Clic sur un bouton du panneau qui a le focus.
    Click(String),
    /// Le texte d'un champ du panneau qui a le focus a changé.
    Type { input: String, text: String },
    /// Échap : fermer le panneau qui a le focus.
    Escape,
}

/// Un panneau a-t-il le focus (le jeu montre alors le curseur et ne prend
/// plus le clavier) ?
pub fn has_focus(views: &[View]) -> bool {
    views.iter().any(|v| v.focused)
}

/// Où est dessiné un élément interactif (pour les tests et le jeu).
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub resource: String,
    pub panel: String,
    pub id: String,
    pub rect: Rect,
}

/// Le peintre garde ce qui doit durer d'une image à l'autre : les textures
/// des images et le texte des champs en cours de saisie.
#[derive(Default)]
pub struct Painter {
    textures: HashMap<(String, String), Option<TextureHandle>>,
    edits: HashMap<(String, String, String), String>,
    hits: Vec<Hit>,
    /// Polices du système en secours ([`Painter::with_system_fonts`]).
    fonts: Option<Fonts>,
}

struct Fonts {
    fallbacks: crate::fonts::Fallbacks,
    installed: bool,
    /// Le dernier texte vérifié : on ne revérifie que s'il change.
    scanned: String,
}

fn anchor(a: Anchor) -> (Align2, Vec2) {
    let m = MARGIN;
    match a {
        Anchor::TopLeft => (Align2::LEFT_TOP, Vec2::new(m, m)),
        Anchor::Top => (Align2::CENTER_TOP, Vec2::new(0.0, m)),
        Anchor::TopRight => (Align2::RIGHT_TOP, Vec2::new(-m, m)),
        Anchor::Left => (Align2::LEFT_CENTER, Vec2::new(m, 0.0)),
        Anchor::Center => (Align2::CENTER_CENTER, Vec2::ZERO),
        Anchor::Right => (Align2::RIGHT_CENTER, Vec2::new(-m, 0.0)),
        Anchor::BottomLeft => (Align2::LEFT_BOTTOM, Vec2::new(m, -m)),
        Anchor::Bottom => (Align2::CENTER_BOTTOM, Vec2::new(0.0, -m)),
        Anchor::BottomRight => (Align2::RIGHT_BOTTOM, Vec2::new(-m, -m)),
    }
}

fn style(text: &str, style: TextStyle) -> RichText {
    let t = RichText::new(text);
    match style {
        TextStyle::Normal => t.color(Color32::from_gray(230)),
        TextStyle::Title => t.size(18.0).strong().color(Color32::WHITE),
        TextStyle::Muted => t.color(Color32::from_gray(150)),
        TextStyle::Success => t.color(Color32::from_rgb(110, 210, 120)),
        TextStyle::Danger => t.color(Color32::from_rgb(235, 95, 85)),
    }
}

/// Décode une image streamée : png ou jpg, pas trop grande.
fn decode(bytes: &[u8]) -> Option<egui::ColorImage> {
    let img = image::load_from_memory(bytes).ok()?;
    if img.width() > MAX_IMAGE_SIDE || img.height() > MAX_IMAGE_SIDE {
        return None;
    }
    let rgba = img.to_rgba8();
    Some(egui::ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw()))
}

impl Painter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Avec les polices du système en secours (symboles, autres écritures),
    /// chargées au premier dessin ; les écritures lourdes (chinois…)
    /// seulement quand un panneau en montre.
    pub fn with_system_fonts() -> Self {
        Self { fonts: Some(Fonts { fallbacks: Default::default(), installed: false, scanned: String::new() }), ..Default::default() }
    }

    /// Vérifie qu'un texte montré hors des panneaux (barre d'état…) a ses
    /// polices. Sans effet sans [`Painter::with_system_fonts`].
    pub fn ensure_text(&mut self, ctx: &Context, text: &str) {
        if let Some(f) = &mut self.fonts {
            if !f.installed {
                f.fallbacks.install(ctx);
                f.installed = true;
            }
            f.fallbacks.ensure(ctx, text);
        }
    }

    fn ensure_fonts(&mut self, ctx: &Context, views: &[View]) {
        let Some(f) = &self.fonts else { return };
        let mut text: String = views.iter().map(View::texts).collect();
        for t in self.edits.values() {
            text.push_str(t);
            text.push('\n');
        }
        if f.installed && text == f.scanned {
            return;
        }
        self.ensure_text(ctx, &text);
        if let Some(f) = &mut self.fonts {
            f.scanned = text;
        }
    }

    /// Éléments interactifs dessinés à la dernière image (boutons et champs
    /// du panneau qui a le focus).
    pub fn hits(&self) -> &[Hit] {
        &self.hits
    }

    /// Dessine les panneaux `views` (dans l'ordre de [`crate::Ui::views`]).
    /// `image` donne le contenu d'un fichier streamé (resource, nom), appelé
    /// une seule fois par image. Renvoie ce que le joueur a fait.
    pub fn draw(&mut self, ctx: &Context, views: &[View], image: &dyn Fn(&str, &str) -> Option<Vec<u8>>) -> Vec<Action> {
        let mut actions = Vec::new();
        self.hits.clear();
        self.ensure_fonts(ctx, views);
        if has_focus(views) && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            actions.push(Action::Escape);
        }
        // Oublie les saisies et les images des panneaux qui ne sont plus là.
        let open: HashSet<(&str, &str)> = views.iter().map(|v| (v.resource.as_str(), v.panel.id.as_str())).collect();
        self.edits.retain(|(r, p, _), _| open.contains(&(r.as_str(), p.as_str())));
        let shown: HashSet<(String, String)> = views.iter().flat_map(|v| images(&v.panel.nodes)).collect();
        self.textures.retain(|k, _| shown.contains(k));
        for (r, n) in &shown {
            if !self.textures.contains_key(&(r.clone(), n.clone())) {
                let tex = image(r, n).and_then(|b| decode(&b)).map(|c| ctx.load_texture(format!("{r}/{n}"), c, egui::TextureOptions::LINEAR));
                self.textures.insert((r.clone(), n.clone()), tex);
            }
        }
        for v in views {
            let (align, offset) = anchor(v.panel.anchor);
            let area = egui::Area::new(Id::new(("leonx-ui", &v.resource, &v.panel.id)))
                .anchor(align, offset)
                .order(if v.focused { Order::Foreground } else { Order::Middle })
                .interactable(v.focused);
            area.show(ctx, |ui| {
                egui::Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(18, 20, 26, 225))
                    .stroke(egui::Stroke::new(1.0_f32, if v.focused { Color32::from_rgb(90, 140, 230) } else { Color32::from_gray(60) }))
                    .corner_radius(6.0)
                    .inner_margin(12.0)
                    .show(ui, |ui| {
                        ui.set_max_width(PANEL_WIDTH);
                        if let Some(t) = &v.panel.title {
                            ui.label(style(t, TextStyle::Title));
                            ui.add_space(4.0);
                        }
                        self.nodes(ui, v, &v.panel.nodes, false, &mut actions);
                    });
            });
        }
        actions
    }

    /// `in_row` : côte à côte ; sinon, un bouton prend toute la largeur
    /// (un menu de jeu : facile à viser).
    fn nodes(&mut self, ui: &mut egui::Ui, v: &View, nodes: &[Node], in_row: bool, actions: &mut Vec<Action>) {
        for n in nodes {
            match n {
                Node::Text { text, style: s } => {
                    ui.label(style(text, *s));
                }
                Node::Button { id, label, disabled } => {
                    let button = egui::Button::new(label.as_str()).min_size(Vec2::new(if in_row { 0.0 } else { ui.available_width() }, BUTTON_HEIGHT));
                    let r = ui.add_enabled(v.focused && !disabled, button);
                    if v.focused {
                        self.hit(v, id, r.rect);
                    }
                    if r.clicked() {
                        actions.push(Action::Click(id.clone()));
                    }
                }
                Node::Input { id, label, value, max_len } => {
                    let key = (v.resource.clone(), v.panel.id.clone(), id.clone());
                    let mut text = self.edits.get(&key).cloned().unwrap_or_else(|| v.values.get(id).unwrap_or(value).clone());
                    ui.horizontal(|ui| {
                        if !label.is_empty() {
                            ui.label(style(label, TextStyle::Normal));
                        }
                        let edit = egui::TextEdit::singleline(&mut text).char_limit(*max_len).desired_width(180.0);
                        let r = ui.add_enabled(v.focused, edit);
                        if v.focused {
                            self.hit(v, id, r.rect);
                        }
                        if r.changed() {
                            let clean: String = text.chars().filter(|c| !c.is_control()).take(*max_len).collect();
                            actions.push(Action::Type { input: id.clone(), text: clean.clone() });
                            self.edits.insert(key, clean);
                        }
                    });
                }
                Node::Progress { value, label } => {
                    let v = if value.is_finite() { value.clamp(0.0, 1.0) } else { 0.0 };
                    let bar = egui::ProgressBar::new(v).desired_width(PANEL_WIDTH.min(260.0));
                    ui.add(if label.is_empty() { bar.show_percentage() } else { bar.text(format!("{label} — {:.0} %", v * 100.0)) });
                }
                Node::Image { resource, name } => match self.textures.get(&(resource.clone(), name.clone())).cloned().flatten() {
                    Some(tex) => {
                        ui.add(egui::Image::new(&tex).max_size(Vec2::new(PANEL_WIDTH - 24.0, 220.0)));
                    }
                    None => {
                        ui.label(style(&format!("[image {resource}/{name} indisponible]"), TextStyle::Muted));
                    }
                },
                Node::Separator => {
                    ui.separator();
                }
                Node::Row { children } => {
                    ui.horizontal_wrapped(|ui| self.nodes(ui, v, children, true, actions));
                }
            }
        }
    }

    fn hit(&mut self, v: &View, id: &str, rect: Rect) {
        self.hits.push(Hit { resource: v.resource.clone(), panel: v.panel.id.clone(), id: id.to_string(), rect });
    }
}

/// Les images d'une liste d'éléments (resource, nom).
fn images(nodes: &[Node]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for n in nodes {
        match n {
            Node::Image { resource, name } => out.push((resource.clone(), name.clone())),
            Node::Row { children } => out.extend(images(children)),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Panel, Ui};
    use egui::{Event, Modifiers, PointerButton, Pos2, RawInput};
    use std::time::Instant;

    fn input(events: Vec<Event>) -> RawInput {
        RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 720.0))), events, ..Default::default() }
    }

    fn frame(ctx: &Context, p: &mut Painter, views: &[View], events: Vec<Event>) -> Vec<Action> {
        // Une zone ancrée se mesure à sa première image, puis se place.
        if ctx.cumulative_pass_nr() == 0 {
            for _ in 0..2 {
                let _ = ctx.run(input(vec![]), |ctx| {
                    p.draw(ctx, views, &|_, _| None);
                });
            }
        }
        let mut out = Vec::new();
        let _ = ctx.run(input(events), |ctx| out = p.draw(ctx, views, &|_, _| None));
        out
    }

    fn click_at(pos: Pos2) -> Vec<Vec<Event>> {
        let press = |pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        vec![vec![Event::PointerMoved(pos)], vec![press(true)], vec![press(false)]]
    }

    fn shop() -> Panel {
        Panel::new("boutique")
            .title("Supérette")
            .focus(true)
            .node(Node::input("quantite", "Quantité", "1"))
            .node(Node::Row { children: vec![Node::button("buy:bread", "Pain 5 $"), Node::button("buy:water", "Eau 3 $")] })
            .node(Node::Button { id: "ferme".into(), label: "Fermé".into(), disabled: true })
    }

    fn setup() -> (Ui, Context, Painter) {
        let now = Instant::now();
        let mut ui = Ui::default();
        ui.show("hud", Panel::new("hud").anchor(Anchor::TopRight).text("100 $").button("hud-btn", "Inerte"), now).unwrap();
        ui.show("shop", shop(), now).unwrap();
        (ui, Context::default(), Painter::new())
    }

    /// Un clic sur un bouton du panneau qui a le focus donne son action ;
    /// l'appliquer au `Ui` donne l'événement de la resource.
    #[test]
    fn click_a_button() {
        let (mut ui, ctx, mut p) = setup();
        let views = ui.views();
        frame(&ctx, &mut p, &views, vec![]);
        let water = p.hits().iter().find(|h| h.id == "buy:water").expect("dessiné").rect;
        assert!(p.hits().iter().all(|h| h.resource == "shop"), "le HUD n'est pas cliquable");
        let mut actions = Vec::new();
        for ev in click_at(water.center()) {
            actions.extend(frame(&ctx, &mut p, &views, ev));
        }
        assert_eq!(actions, [Action::Click("buy:water".into())]);
        let (res, ev) = ui.click("buy:water").unwrap();
        assert_eq!((res.as_str(), ev.id.as_deref()), ("shop", Some("buy:water")));
    }

    /// Un bouton désactivé, ou un bouton d'un panneau sans focus, ne réagit pas.
    #[test]
    fn inert_buttons() {
        let (ui, ctx, mut p) = setup();
        let views = ui.views();
        frame(&ctx, &mut p, &views, vec![]);
        let closed = p.hits().iter().find(|h| h.id == "ferme").unwrap().rect;
        let mut actions = Vec::new();
        for ev in click_at(closed.center()) {
            actions.extend(frame(&ctx, &mut p, &views, ev));
        }
        // Le bouton du HUD, en haut à droite de l'écran.
        for ev in click_at(Pos2::new(1280.0 - MARGIN - 30.0, MARGIN + 30.0)) {
            actions.extend(frame(&ctx, &mut p, &views, ev));
        }
        assert!(actions.is_empty(), "{actions:?}");
    }

    /// Taper dans un champ : le texte (sans caractères de contrôle, borné)
    /// part en action, et reste affiché d'une image à l'autre.
    #[test]
    fn type_in_a_field() {
        let (mut ui, ctx, mut p) = setup();
        let views = ui.views();
        frame(&ctx, &mut p, &views, vec![]);
        let field = p.hits().iter().find(|h| h.id == "quantite").unwrap().rect;
        for ev in click_at(field.center()) {
            frame(&ctx, &mut p, &views, ev);
        }
        let a = frame(&ctx, &mut p, &views, vec![Event::Key { key: egui::Key::End, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }, Event::Text("2".into())]);
        assert_eq!(a, [Action::Type { input: "quantite".into(), text: "12".into() }]);
        ui.type_text("quantite", "12").unwrap();
        assert_eq!(ui.click("buy:bread").unwrap().1.values["quantite"], "12");
        // Sans nouvelle frappe, rien ne repart.
        assert!(frame(&ctx, &mut p, &ui.views(), vec![]).is_empty());
    }

    /// Échap : une action, seulement si un panneau a le focus.
    #[test]
    fn escape_closes() {
        let (mut ui, ctx, mut p) = setup();
        let esc = || vec![Event::Key { key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }];
        assert_eq!(frame(&ctx, &mut p, &ui.views(), esc()), [Action::Escape]);
        ui.escape().unwrap();
        assert!(!has_focus(&ui.views()));
        assert!(frame(&ctx, &mut p, &ui.views(), esc()).is_empty(), "le HUD ne se ferme pas");
    }

    /// Les images : décodées une fois, gardées tant qu'on les affiche ; une
    /// image illisible ou trop grande est remplacée par un texte.
    #[test]
    fn images_are_decoded_once() {
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(4, 2, image::Rgba([200, 30, 30, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let now = Instant::now();
        let mut ui = Ui::default();
        let panel = Panel::new("logo").node(Node::Image { resource: "r".into(), name: "logo.png".into() }).node(Node::Image { resource: "r".into(), name: "faux.png".into() });
        ui.show("r", panel, now).unwrap();
        let (ctx, mut p) = (Context::default(), Painter::new());
        let calls = std::cell::Cell::new(0);
        let load = |_: &str, n: &str| {
            calls.set(calls.get() + 1);
            (n == "logo.png").then(|| png.clone()).or(Some(b"pas une image".to_vec()))
        };
        for _ in 0..3 {
            let _ = ctx.run(input(vec![]), |ctx| {
                p.draw(ctx, &ui.views(), &load);
            });
        }
        assert_eq!(calls.get(), 2, "une fois par image");
        assert!(p.textures[&("r".into(), "logo.png".into())].as_ref().is_some_and(|t| t.size() == [4, 2]));
        assert!(p.textures[&("r".into(), "faux.png".into())].is_none());
        ui.hide("r", "logo");
        let _ = ctx.run(input(vec![]), |ctx| {
            p.draw(ctx, &ui.views(), &load);
        });
        assert!(p.textures.is_empty(), "texture libérée");
        let big = image::RgbaImage::new(MAX_IMAGE_SIDE + 1, 1);
        let mut buf = Vec::new();
        big.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png).unwrap();
        assert!(decode(&buf).is_none());
    }

    fn has(ctx: &Context, c: char) -> bool {
        ctx.fonts(|f| f.has_glyph(&egui::FontId::proportional(14.0), c))
    }

    /// Polices du système : le chinois n'est lu que quand un panneau en
    /// montre (test passé si le PC n'a pas de police chinoise connue).
    #[test]
    fn system_fonts_follow_the_panels() {
        use crate::fonts::Group;
        let now = Instant::now();
        let mut ui = Ui::default();
        ui.show("hud", Panel::new("hud").text("● Москва → 100 $"), now).unwrap();
        let (ctx, mut p) = (Context::default(), Painter::with_system_fonts());
        frame(&ctx, &mut p, &ui.views(), vec![]);
        frame(&ctx, &mut p, &ui.views(), vec![]);
        if !has(&ctx, '●') {
            eprintln!("aucune police système connue : test passé");
            return;
        }
        assert!(has(&ctx, 'Д'));
        assert!(!has(&ctx, '中'), "pas de chinois à l'écran : police non lue");
        ui.show("hud", Panel::new("hud").text("商店 ★"), now + std::time::Duration::from_secs(1)).unwrap();
        frame(&ctx, &mut p, &ui.views(), vec![]);
        frame(&ctx, &mut p, &ui.views(), vec![]);
        assert_eq!(Group::of('商'), Some(Group::Cjk));
        if cfg!(windows) {
            assert!(has(&ctx, '商'), "chinois chargé dès qu'un panneau en montre");
        }
        // Sans polices système (tests, surcouche) : rien n'est chargé.
        let (ctx2, mut plain) = (Context::default(), Painter::new());
        frame(&ctx2, &mut plain, &ui.views(), vec![]);
        frame(&ctx2, &mut plain, &ui.views(), vec![]);
        assert!(!has(&ctx2, '●'));
    }
}
