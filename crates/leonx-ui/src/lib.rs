//! Interface LEONX : l'équivalent de la NUI de FiveM, sans navigateur.
//!
//! Sur FiveM, l'interface est une page web (CEF) : c'est une des premières
//! causes de crash (« out of memory » du processus CEF), de souris bloquée à
//! l'écran (focus jamais rendu), et de failles (un pseudo ou un message de
//! chat contenant du HTML exécuté chez tout le monde).
//!
//! Ici, un script décrit des **panneaux** en Rust (texte, boutons, champs,
//! barres, images streamées) ; le client les valide et les dessine lui-même.
//! - Aucun HTML ni JavaScript : un texte reste du texte, pas d'injection.
//! - Tailles bornées (panneaux, éléments, textes), mises à jour limitées par
//!   seconde : un script ne peut pas saturer l'interface.
//! - Un seul panneau a le focus (clavier et souris) ; **Échap le ferme
//!   toujours**, quoi que fasse le script : le joueur n'est jamais bloqué.
//! - Les panneaux d'une resource arrêtée ou en défaut disparaissent.
//! - Une resource ne voit et ne modifie que ses propres panneaux, et reçoit
//!   seulement leurs événements.

#[cfg(feature = "egui")]
pub mod draw;
#[cfg(feature = "egui")]
pub mod fonts;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub const MAX_PANELS_PER_RESOURCE: usize = 16;
pub const MAX_NODES: usize = 400;
pub const MAX_DEPTH: usize = 8;
pub const MAX_TEXT: usize = 1000;
pub const MAX_ID_LEN: usize = 64;
pub const MAX_INPUT_LEN: usize = 256;
/// Mises à jour par seconde et par resource (avec une réserve pour les rafales).
pub const UPDATES_PER_SEC: f64 = 30.0;
pub const UPDATES_BURST: f64 = 60.0;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum TextStyle {
    #[default]
    Normal,
    Title,
    Muted,
    Success,
    Danger,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Anchor {
    TopLeft,
    Top,
    TopRight,
    Left,
    #[default]
    Center,
    Right,
    BottomLeft,
    Bottom,
    BottomRight,
}

/// Élément d'un panneau.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Node {
    Text {
        text: String,
        #[serde(default)]
        style: TextStyle,
    },
    Button {
        id: String,
        label: String,
        #[serde(default)]
        disabled: bool,
    },
    /// Champ de saisie : sa valeur accompagne chaque clic du panneau.
    Input {
        id: String,
        #[serde(default)]
        label: String,
        #[serde(default)]
        value: String,
        #[serde(default = "default_max_len")]
        max_len: usize,
    },
    /// Barre de progression (0 à 1).
    Progress {
        value: f32,
        #[serde(default)]
        label: String,
    },
    /// Image streamée par une resource (dossier `stream/`, png ou jpg).
    Image { resource: String, name: String },
    Separator,
    /// Éléments côte à côte.
    Row { children: Vec<Node> },
}

fn default_max_len() -> usize {
    32
}

impl Node {
    pub fn text(text: impl Into<String>) -> Self {
        Node::Text { text: text.into(), style: TextStyle::Normal }
    }

    pub fn styled(text: impl Into<String>, style: TextStyle) -> Self {
        Node::Text { text: text.into(), style }
    }

    pub fn button(id: impl Into<String>, label: impl Into<String>) -> Self {
        Node::Button { id: id.into(), label: label.into(), disabled: false }
    }

    pub fn input(id: impl Into<String>, label: impl Into<String>, value: impl Into<String>) -> Self {
        Node::Input { id: id.into(), label: label.into(), value: value.into(), max_len: default_max_len() }
    }

    pub fn progress(value: f32, label: impl Into<String>) -> Self {
        Node::Progress { value, label: label.into() }
    }
}

/// Un panneau : une fenêtre, un menu, un élément de HUD.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct Panel {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub anchor: Anchor,
    /// Prend le clavier et la souris (menu). Sans focus : affichage seul (HUD).
    #[serde(default)]
    pub focus: bool,
    #[serde(default)]
    pub nodes: Vec<Node>,
}

impl Panel {
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: id.into(), ..Default::default() }
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn anchor(mut self, anchor: Anchor) -> Self {
        self.anchor = anchor;
        self
    }

    pub fn focus(mut self, focus: bool) -> Self {
        self.focus = focus;
        self
    }

    pub fn node(mut self, node: Node) -> Self {
        self.nodes.push(node);
        self
    }

    pub fn text(self, text: impl Into<String>) -> Self {
        self.node(Node::text(text))
    }

    pub fn button(self, id: impl Into<String>, label: impl Into<String>) -> Self {
        self.node(Node::button(id, label))
    }

    pub fn separator(self) -> Self {
        self.node(Node::Separator)
    }

    /// Vérifie le panneau. `asset_ok(resource, nom)` : l'image est-elle un
    /// fichier streamé connu ?
    pub fn validate(&self, asset_ok: impl Fn(&str, &str) -> bool) -> Result<(), String> {
        check_id(&self.id, "panneau")?;
        if let Some(t) = &self.title {
            check_text(t)?;
        }
        let mut count = 0;
        let mut ids = Vec::new();
        check_nodes(&self.nodes, 1, &mut count, &mut ids, &asset_ok)?;
        ids.sort_unstable();
        if let Some(w) = ids.windows(2).find(|w| w[0] == w[1]) {
            return Err(format!("identifiant `{}` utilisé deux fois dans le panneau", w[0]));
        }
        Ok(())
    }

    fn find(&self, id: &str) -> Option<&Node> {
        fn walk<'a>(nodes: &'a [Node], id: &str) -> Option<&'a Node> {
            nodes.iter().find_map(|n| match n {
                Node::Button { id: i, .. } | Node::Input { id: i, .. } if i == id => Some(n),
                Node::Row { children } => walk(children, id),
                _ => None,
            })
        }
        walk(&self.nodes, id)
    }

    fn inputs(&self) -> Vec<(String, String, usize)> {
        fn walk(nodes: &[Node], out: &mut Vec<(String, String, usize)>) {
            for n in nodes {
                match n {
                    Node::Input { id, value, max_len, .. } => out.push((id.clone(), value.clone(), *max_len)),
                    Node::Row { children } => walk(children, out),
                    _ => {}
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.nodes, &mut out);
        out
    }
}

fn check_id(id: &str, what: &str) -> Result<(), String> {
    let ok = !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.'));
    if ok {
        Ok(())
    } else {
        Err(format!("identifiant de {what} invalide `{id}` (a-z, 0-9, _ - : . ; {MAX_ID_LEN} caractères maximum)"))
    }
}

fn check_text(t: &str) -> Result<(), String> {
    if t.chars().count() > MAX_TEXT {
        return Err(format!("texte trop long ({MAX_TEXT} caractères maximum)"));
    }
    Ok(())
}

fn check_nodes(
    nodes: &[Node],
    depth: usize,
    count: &mut usize,
    ids: &mut Vec<String>,
    asset_ok: &impl Fn(&str, &str) -> bool,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!("panneau trop imbriqué ({MAX_DEPTH} niveaux maximum)"));
    }
    for n in nodes {
        *count += 1;
        if *count > MAX_NODES {
            return Err(format!("panneau trop grand ({MAX_NODES} éléments maximum)"));
        }
        match n {
            Node::Text { text, .. } => check_text(text)?,
            Node::Button { id, label, .. } => {
                check_id(id, "bouton")?;
                check_text(label)?;
                ids.push(id.clone());
            }
            Node::Input { id, label, value, max_len } => {
                check_id(id, "champ")?;
                check_text(label)?;
                if *max_len == 0 || *max_len > MAX_INPUT_LEN {
                    return Err(format!("champ `{id}` : longueur maximale de 1 à {MAX_INPUT_LEN}"));
                }
                if value.chars().count() > *max_len {
                    return Err(format!("champ `{id}` : valeur plus longue que max_len"));
                }
                ids.push(id.clone());
            }
            Node::Progress { value, label } => {
                if !value.is_finite() {
                    return Err("barre de progression : valeur invalide".into());
                }
                check_text(label)?;
            }
            Node::Image { resource, name } => {
                let lower = name.to_ascii_lowercase();
                let image = [".png", ".jpg", ".jpeg"].iter().any(|e| lower.ends_with(e));
                if !image || !asset_ok(resource, name) {
                    return Err(format!("image `{resource}/{name}` : pas un fichier streamé png ou jpg"));
                }
            }
            Node::Separator => {}
            Node::Row { children } => check_nodes(children, depth + 1, count, ids, asset_ok)?,
        }
    }
    Ok(())
}

/// Événement envoyé à la resource propriétaire d'un panneau.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct UiEvent {
    pub panel: String,
    /// `click` ou `closed` (Échap, ou panneau fermé par le joueur).
    pub kind: String,
    #[serde(default)]
    pub id: Option<String>,
    /// Valeurs des champs du panneau au moment du clic.
    #[serde(default)]
    pub values: BTreeMap<String, String>,
}

/// Résultat de [`Ui::show`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    New,
    Updated,
    Unchanged,
    /// Trop de mises à jour : ignorée (la suivante passera).
    Throttled,
}

struct Bucket {
    tokens: f64,
    last: Instant,
}

struct Open {
    panel: Panel,
    /// Valeurs saisies par le joueur (champ → texte).
    values: BTreeMap<String, String>,
}

/// Panneaux affichés chez le joueur.
#[derive(Default)]
pub struct Ui {
    panels: BTreeMap<(String, String), Open>,
    /// Pile des panneaux qui ont pris le focus (le dernier l'a).
    focus: Vec<(String, String)>,
    buckets: BTreeMap<String, Bucket>,
    /// Change à chaque modification de ce qui est affiché.
    version: u64,
}

/// Un panneau tel qu'il faut le dessiner : ce qu'il contient, ce que le
/// joueur y a tapé, et s'il a le focus.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub resource: String,
    pub panel: Panel,
    pub values: BTreeMap<String, String>,
    pub focused: bool,
}

impl View {
    /// Tout le texte que le panneau affiche (titre, textes, boutons, champs
    /// et leurs valeurs), séparé par des sauts de ligne : pour choisir les
    /// polices qu'il faut.
    pub fn texts(&self) -> String {
        fn walk(nodes: &[Node], out: &mut String) {
            for n in nodes {
                let parts: Vec<&str> = match n {
                    Node::Text { text, .. } => vec![text],
                    Node::Button { label, .. } | Node::Progress { label, .. } => vec![label],
                    Node::Input { label, value, .. } => vec![label, value],
                    Node::Row { children } => {
                        walk(children, out);
                        vec![]
                    }
                    Node::Image { .. } | Node::Separator => vec![],
                };
                for p in parts.into_iter().filter(|p| !p.is_empty()) {
                    out.push_str(p);
                    out.push('\n');
                }
            }
        }
        let mut out = self.panel.title.clone().map(|t| t + "\n").unwrap_or_default();
        walk(&self.panel.nodes, &mut out);
        for v in self.values.values() {
            out.push_str(v);
            out.push('\n');
        }
        out
    }
}

impl Ui {
    /// Affiche ou met à jour un panneau de `resource` (déjà validé).
    pub fn show(&mut self, resource: &str, panel: Panel, now: Instant) -> Result<Shown, String> {
        let b = self.buckets.entry(resource.to_string()).or_insert(Bucket { tokens: UPDATES_BURST, last: now });
        b.tokens = (b.tokens + now.saturating_duration_since(b.last).as_secs_f64() * UPDATES_PER_SEC).min(UPDATES_BURST);
        b.last = now;
        if b.tokens < 1.0 {
            return Ok(Shown::Throttled);
        }
        b.tokens -= 1.0;

        let key = (resource.to_string(), panel.id.clone());
        let mine = self.panels.keys().filter(|(r, _)| r == resource).count();
        if !self.panels.contains_key(&key) && mine >= MAX_PANELS_PER_RESOURCE {
            return Err(format!("trop de panneaux ouverts ({MAX_PANELS_PER_RESOURCE} par resource)"));
        }
        let focus = panel.focus;
        let shown = match self.panels.get_mut(&key) {
            Some(open) if open.panel == panel => Shown::Unchanged,
            Some(open) => {
                // Les champs gardent ce que le joueur a tapé s'ils existent encore.
                let inputs = panel.inputs();
                open.values.retain(|k, _| inputs.iter().any(|(id, _, _)| id == k));
                open.panel = panel;
                Shown::Updated
            }
            None => {
                self.panels.insert(key.clone(), Open { panel, values: BTreeMap::new() });
                Shown::New
            }
        };
        self.focus.retain(|k| *k != key || focus);
        if focus && self.focus.last() != Some(&key) {
            self.focus.retain(|k| *k != key);
            self.focus.push(key);
        }
        if shown != Shown::Unchanged {
            self.version += 1;
        }
        Ok(shown)
    }

    pub fn hide(&mut self, resource: &str, id: &str) -> bool {
        let key = (resource.to_string(), id.to_string());
        self.focus.retain(|k| *k != key);
        let removed = self.panels.remove(&key).is_some();
        self.version += removed as u64;
        removed
    }

    /// Ferme tous les panneaux d'une resource (arrêtée ou en défaut).
    pub fn remove_resource(&mut self, resource: &str) -> usize {
        self.focus.retain(|(r, _)| r != resource);
        self.buckets.remove(resource);
        let before = self.panels.len();
        self.panels.retain(|(r, _), _| r != resource);
        let n = before - self.panels.len();
        self.version += (n > 0) as u64;
        n
    }

    /// Change à chaque modification de ce qui est affiché (pour ne redessiner
    /// que si besoin).
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Les panneaux dans l'ordre où les dessiner : d'abord ceux sans focus
    /// (HUD), puis ceux qui l'ont pris, le dernier (qui a le focus) dessus.
    pub fn views(&self) -> Vec<View> {
        let view = |key: &(String, String), open: &Open| View {
            resource: key.0.clone(),
            panel: open.panel.clone(),
            values: open.values.clone(),
            focused: self.focus.last() == Some(key),
        };
        let mut out: Vec<View> = self.panels.iter().filter(|(k, _)| !self.focus.contains(k)).map(|(k, o)| view(k, o)).collect();
        out.extend(self.focus.iter().filter_map(|k| self.panels.get(k).map(|o| view(k, o))));
        out
    }

    pub fn resources(&self) -> Vec<String> {
        let mut r: Vec<String> = self.panels.keys().map(|(r, _)| r.clone()).collect();
        r.dedup();
        r
    }

    /// Panneau qui a le focus (resource, id).
    pub fn focused(&self) -> Option<(&str, &str)> {
        self.focus.last().map(|(r, i)| (r.as_str(), i.as_str()))
    }

    pub fn ids_of(&self, resource: &str) -> Vec<String> {
        self.panels.keys().filter(|(r, _)| r == resource).map(|(_, i)| i.clone()).collect()
    }

    /// Échap : ferme le panneau qui a le focus, toujours. Renvoie sa
    /// resource et l'événement `closed` à lui envoyer.
    pub fn escape(&mut self) -> Option<(String, UiEvent)> {
        let (resource, id) = self.focus.pop()?;
        self.panels.remove(&(resource.clone(), id.clone()));
        self.version += 1;
        let event = UiEvent { panel: id, kind: "closed".into(), id: None, values: BTreeMap::new() };
        Some((resource, event))
    }

    /// Le joueur tape dans un champ du panneau qui a le focus.
    pub fn type_text(&mut self, input: &str, text: &str) -> Result<(), String> {
        let key = self.focus.last().cloned().ok_or("aucun panneau n'a le focus")?;
        let open = self.panels.get_mut(&key).ok_or("panneau introuvable")?;
        let (_, _, max_len) =
            open.panel.inputs().into_iter().find(|(id, _, _)| id == input).ok_or(format!("champ `{input}` introuvable"))?;
        let clean: String = text.chars().filter(|c| !c.is_control()).take(max_len).collect();
        if open.values.get(input) != Some(&clean) {
            open.values.insert(input.to_string(), clean);
            self.version += 1;
        }
        Ok(())
    }

    /// Le joueur clique un bouton du panneau qui a le focus (seul ce panneau a
    /// la souris). Renvoie la resource et l'événement `click`.
    pub fn click(&mut self, button: &str) -> Result<(String, UiEvent), String> {
        let (resource, id) = self.focus.last().cloned().ok_or("aucun panneau n'a le focus")?;
        let open = self.panels.get(&(resource.clone(), id.clone())).ok_or("panneau introuvable")?;
        match open.panel.find(button) {
            Some(Node::Button { disabled: false, .. }) => {}
            Some(Node::Button { .. }) => return Err(format!("bouton `{button}` désactivé")),
            _ => return Err(format!("bouton `{button}` introuvable")),
        }
        let mut values: BTreeMap<String, String> =
            open.panel.inputs().into_iter().map(|(id, value, _)| (id, value)).collect();
        values.extend(open.values.clone());
        Ok((resource, UiEvent { panel: id, kind: "click".into(), id: Some(button.to_string()), values }))
    }

    /// Rendu texte (client de test, journal).
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        for ((resource, id), open) in &self.panels {
            let p = &open.panel;
            let focus = if self.focus.last() == Some(&(resource.clone(), id.clone())) { " [focus]" } else { "" };
            let title = p.title.as_deref().unwrap_or("");
            out.push_str(&format!("┌─ {resource}/{id} {title} ({:?}){focus}\n", p.anchor));
            render_nodes(&p.nodes, &open.values, &mut out, "│ ");
            out.push_str("└─\n");
        }
        out
    }
}

fn render_nodes(nodes: &[Node], values: &BTreeMap<String, String>, out: &mut String, indent: &str) {
    for n in nodes {
        let line = match n {
            Node::Text { text, style: TextStyle::Title } => format!("== {text} =="),
            Node::Text { text, style: TextStyle::Danger } => format!("(!) {text}"),
            Node::Text { text, style: TextStyle::Success } => format!("(ok) {text}"),
            Node::Text { text, .. } => text.clone(),
            Node::Button { id, label, disabled } => {
                format!("[{label}] <{id}>{}", if *disabled { " (désactivé)" } else { "" })
            }
            Node::Input { id, label, value, .. } => {
                let v = values.get(id).unwrap_or(value);
                format!("{label} : «{v}» <{id}>")
            }
            Node::Progress { value, label } => {
                let v = value.clamp(0.0, 1.0);
                let filled = (v * 20.0).round() as usize;
                format!("{label} [{}{}] {:.0} %", "#".repeat(filled), ".".repeat(20 - filled), v * 100.0)
            }
            Node::Image { resource, name } => format!("<image {resource}/{name}>"),
            Node::Separator => "────────".into(),
            Node::Row { children } => {
                let mut row = String::new();
                render_nodes(children, values, &mut row, "");
                row.lines().collect::<Vec<_>>().join("  |  ")
            }
        };
        out.push_str(indent);
        out.push_str(&line);
        out.push('\n');
    }
}

/// Délai conseillé entre deux nettoyages (panneaux de resources arrêtées).
pub const CLEANUP_EVERY: Duration = Duration::from_secs(1);

#[cfg(test)]
mod tests {
    use super::*;

    fn shop() -> Panel {
        Panel::new("boutique")
            .title("Supérette")
            .focus(true)
            .text("Choisissez")
            .node(Node::input("quantite", "Quantité", "1"))
            .node(Node::Row { children: vec![Node::button("buy:bread", "Pain 5 $"), Node::button("buy:water", "Eau 3 $")] })
            .node(Node::Button { id: "closed".into(), label: "Fermé".into(), disabled: true })
    }

    #[test]
    fn validation_bounds_everything() {
        assert!(shop().validate(|_, _| true).is_ok());
        assert!(Panel::new("bad id!").validate(|_, _| true).is_err());
        let huge = Panel::new("p").text("x".repeat(MAX_TEXT + 1));
        assert!(huge.validate(|_, _| true).is_err());
        let mut many = Panel::new("p");
        for i in 0..=MAX_NODES {
            many = many.text(i.to_string());
        }
        assert!(many.validate(|_, _| true).is_err());
        let mut deep = Node::text("x");
        for _ in 0..MAX_DEPTH + 1 {
            deep = Node::Row { children: vec![deep] };
        }
        assert!(Panel::new("p").node(deep).validate(|_, _| true).is_err());
        let dup = Panel::new("p").button("a", "A").button("a", "B");
        assert!(dup.validate(|_, _| true).is_err());
        let img = Panel::new("p").node(Node::Image { resource: "r".into(), name: "logo.png".into() });
        assert!(img.validate(|_, _| true).is_ok());
        assert!(img.validate(|_, _| false).is_err(), "image non streamée");
        let exe = Panel::new("p").node(Node::Image { resource: "r".into(), name: "virus.exe".into() });
        assert!(exe.validate(|_, _| true).is_err());
        assert!(Panel::new("p").node(Node::progress(f32::NAN, "")).validate(|_, _| true).is_err());
        // Du HTML reste du texte : rien n'est interprété.
        let html = Panel::new("p").text("<img src=x onerror=alert(1)>");
        assert!(html.validate(|_, _| true).is_ok());
        assert!(Ui::default().render_text().is_empty());
    }

    #[test]
    fn focus_clicks_and_escape() {
        let now = Instant::now();
        let mut ui = Ui::default();
        ui.show("hud-res", Panel::new("hud").anchor(Anchor::TopRight).text("100 $"), now).unwrap();
        assert!(ui.click("x").is_err(), "un HUD n'a pas la souris");
        assert_eq!(ui.show("shop", shop(), now), Ok(Shown::New));
        assert_eq!(ui.focused(), Some(("shop", "boutique")));
        assert!(ui.click("closed").is_err(), "désactivé");
        assert!(ui.click("nope").is_err());
        ui.type_text("quantite", "3\u{7}").unwrap();
        let (res, ev) = ui.click("buy:water").unwrap();
        assert_eq!(res, "shop");
        assert_eq!(ev.values.get("quantite").map(String::as_str), Some("3"));
        // Une mise à jour garde la saisie, et n'est rien si rien ne change.
        assert_eq!(ui.show("shop", shop().text("Merci"), now), Ok(Shown::Updated));
        assert_eq!(ui.show("shop", shop().text("Merci"), now), Ok(Shown::Unchanged));
        assert_eq!(ui.click("buy:bread").unwrap().1.values["quantite"], "3");
        assert!(ui.render_text().contains("«3»"));
        // Échap ferme toujours, et prévient la resource.
        let (res, ev) = ui.escape().unwrap();
        assert_eq!((res.as_str(), ev.kind.as_str(), ev.panel.as_str()), ("shop", "closed", "boutique"));
        assert_eq!(ui.focused(), None);
        assert!(ui.escape().is_none(), "Échap ne ferme pas le HUD");
        assert_eq!(ui.ids_of("hud-res"), vec!["hud".to_string()]);
    }

    #[test]
    fn resources_are_isolated_and_limited() {
        let now = Instant::now();
        let mut ui = Ui::default();
        ui.show("a", Panel::new("menu").focus(true), now).unwrap();
        ui.show("b", Panel::new("menu").focus(true), now).unwrap();
        assert_eq!(ui.focused(), Some(("b", "menu")));
        assert!(!ui.hide("b", "autre"));
        assert!(ui.hide("b", "menu"));
        assert_eq!(ui.focused(), Some(("a", "menu")), "le focus revient au précédent");
        assert_eq!(ui.remove_resource("a"), 1);
        assert_eq!(ui.focused(), None);

        for i in 0..MAX_PANELS_PER_RESOURCE {
            ui.show("c", Panel::new(format!("p{i}")), now + Duration::from_secs(i as u64)).unwrap();
        }
        assert!(ui.show("c", Panel::new("de-trop"), now + Duration::from_secs(60)).is_err());

        // Débit : au-delà de la réserve, les mises à jour sont ignorées.
        let mut throttled = 0;
        for i in 0..200 {
            if ui.show("d", Panel::new("hud").text(i.to_string()), now) == Ok(Shown::Throttled) {
                throttled += 1;
            }
        }
        assert_eq!(throttled, 200 - UPDATES_BURST as usize);
        let later = now + Duration::from_secs(1);
        assert_ne!(ui.show("d", Panel::new("hud").text("x"), later), Ok(Shown::Throttled));
    }

    #[test]
    fn views_in_drawing_order() {
        let now = Instant::now();
        let mut ui = Ui::default();
        let v0 = ui.version();
        ui.show("a", Panel::new("menu").focus(true), now).unwrap();
        ui.show("hud", Panel::new("hud").text("100 $"), now).unwrap();
        ui.show("b", shop(), now).unwrap();
        let order: Vec<(String, bool)> = ui.views().into_iter().map(|v| (v.resource, v.focused)).collect();
        assert_eq!(order, [("hud".into(), false), ("a".into(), false), ("b".into(), true)]);
        let v1 = ui.version();
        assert!(v1 > v0);
        ui.show("hud", Panel::new("hud").text("100 $"), now).unwrap();
        assert_eq!(ui.version(), v1, "rien n'a changé");
        ui.type_text("quantite", "4").unwrap();
        assert_eq!(ui.views()[2].values["quantite"], "4");
        let v2 = ui.version();
        assert!(v2 > v1);
        ui.type_text("quantite", "4").unwrap();
        assert_eq!(ui.version(), v2);
        ui.escape();
        assert!(ui.version() > v2);
        assert!(ui.views()[1].focused, "le focus revient au menu de a");
    }

    #[test]
    fn panels_round_trip_as_json() {
        let json = serde_json::to_string(&shop()).unwrap();
        let back: Panel = serde_json::from_str(&json).unwrap();
        assert_eq!(back, shop());
        let minimal: Panel = serde_json::from_str(r#"{"id":"x","nodes":[{"type":"text","text":"a"}]}"#).unwrap();
        assert_eq!(minimal.anchor, Anchor::Center);
    }

    #[test]
    fn texts_of_a_view() {
        let mut ui = Ui::default();
        let p = Panel::new("p")
            .title("Магазин")
            .text("★ 100 $")
            .node(Node::Row { children: vec![Node::button("b", "购买")] })
            .node(Node::input("q", "수량", "1"))
            .node(Node::Image { resource: "r".into(), name: "图.png".into() });
        ui.show("r", p, Instant::now()).unwrap();
        let t = ui.views()[0].texts();
        for part in ["Магазин", "★ 100 $", "购买", "수량"] {
            assert!(t.contains(part), "{part} absent de {t:?}");
        }
        assert!(!t.contains("图.png"), "le nom d'un fichier ne s'affiche pas");
    }
}
