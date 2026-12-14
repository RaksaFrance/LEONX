//! Fenêtre « Compte LEONX » du launcher.
//!
//! Elle montre le compte du profil et ses PC, et permet de créer un compte,
//! de lier ce PC à un compte (code), d'accepter le code d'un autre PC, d'en
//! retirer un, et de reprendre le compte avec la clé de secours.
//!
//! L'affichage ne fait que renvoyer des [`Op`] ; le launcher les exécute
//! dans un fil ([`run`], appels bloquants au service) et rend le résultat
//! ([`Done`]) à [`Panel::apply`].

use eframe::egui::{self, Color32, RichText};
use leonx_profile::account::{self as acc, Saved};
use leonx_profile::identity;
use std::collections::HashMap;
use std::path::PathBuf;

/// Ce que le joueur demande.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// Relire le compte et ses PC auprès du service.
    Refresh,
    Create { name: String },
    /// Ce PC demande à rejoindre un compte.
    Request,
    Accept { code: String },
    Remove { target: String },
    Recover { name: String, key: String },
    /// Effacer la clé de secours de ce PC (après l'avoir copiée ailleurs).
    ForgetRescue { path: PathBuf },
}

/// Un PC du compte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub added: u64,
    pub last_used: u64,
    pub current: bool,
}

/// Résultat d'une [`Op`].
#[derive(Debug, Clone, PartialEq)]
pub enum Done {
    /// Le compte et ses PC (None : ce PC n'est lié à aucun compte).
    Account(Option<(Saved, Vec<Device>)>),
    Created { saved: Saved, rescue: PathBuf },
    Code(String),
    Accepted(String),
    Removed(String),
    Recovered(Saved),
    RescueForgotten,
    Error(String),
}

/// Exécute une demande (bloquant : dans un fil à part).
pub fn run(op: Op, url: &str, profile: &str) -> Done {
    match run_inner(op, url, profile) {
        Ok(d) => d,
        Err(e) => Done::Error(format!("{e:#}")),
    }
}

fn run_inner(op: Op, url: &str, profile: &str) -> anyhow::Result<Done> {
    if url.trim().is_empty() && !matches!(op, Op::ForgetRescue { .. }) {
        anyhow::bail!("indiquez l'adresse du service de comptes");
    }
    let url = url.trim();
    let id = identity::load_or_create(profile)?;
    Ok(match op {
        Op::Refresh => match acc::devices(url, &id) {
            Ok(v) => {
                let saved = Saved { url: url.into(), account: v["account"].as_str().unwrap_or_default().into(), name: v["name"].as_str().unwrap_or_default().into() };
                acc::save(profile, &saved)?;
                let devices = v["devices"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|d| Device {
                        id: d["id"].as_str().unwrap_or_default().into(),
                        added: d["added"].as_u64().unwrap_or(0),
                        last_used: d["last_used"].as_u64().unwrap_or(0),
                        current: d["id"] == v["current"],
                    })
                    .collect();
                Done::Account(Some((saved, devices)))
            }
            Err(e) if e.to_string().contains("aucun compte") => {
                // Retiré depuis un autre PC (ou jamais lié) : on garde l'adresse seule.
                acc::save(profile, &Saved { url: url.into(), account: String::new(), name: String::new() })?;
                Done::Account(None)
            }
            Err(e) => return Err(e),
        },
        Op::Create { name } => {
            let (saved, rescue) = acc::create(url, &id, name.trim())?;
            acc::save(profile, &saved)?;
            Done::Created { rescue: acc::save_rescue(&saved.name, &rescue)?, saved }
        }
        Op::Request => {
            let code = acc::request(url, &id)?;
            if acc::load(profile).is_none() {
                acc::save(profile, &Saved { url: url.into(), account: String::new(), name: String::new() })?;
            }
            Done::Code(code)
        }
        Op::Accept { code } => Done::Accepted(acc::accept(url, &id, &code)?),
        Op::Remove { target } => {
            acc::remove(url, &id, &target)?;
            Done::Removed(target)
        }
        Op::Recover { name, key } => {
            let account = acc::recover(url, &id, name.trim(), key.trim())?;
            let saved = Saved { url: url.into(), account, name: name.trim().into() };
            acc::save(profile, &saved)?;
            Done::Recovered(saved)
        }
        Op::ForgetRescue { path } => {
            std::fs::remove_file(&path)?;
            Done::RescueForgotten
        }
    })
}

/// La fenêtre et ce qu'elle retient.
#[derive(Default)]
pub struct Panel {
    pub open: bool,
    /// Adresse du service de comptes.
    pub url: String,
    /// Le compte de ce PC (None : aucun, ou pas encore lu).
    pub account: Option<Saved>,
    pub devices: Vec<Device>,
    /// Une demande est en cours.
    pub busy: bool,
    pub message: Option<(String, bool)>,
    name: String,
    code_in: String,
    rescue_name: String,
    rescue_key: String,
    /// Code de liaison reçu (ce PC le montre à un PC déjà lié).
    code_out: Option<String>,
    /// Clé de secours écrite sur ce PC, à copier ailleurs.
    rescue_file: Option<PathBuf>,
    /// PC à retirer, en attente de confirmation.
    confirm_remove: Option<String>,
    confirm_forget: bool,
    /// Où sont les boutons (pour les tests).
    pub hits: HashMap<String, egui::Rect>,
}

fn date(secs: u64) -> String {
    acc::date(secs)
}

impl Panel {
    pub fn new(url: String, account: Option<Saved>) -> Self {
        Self { url, account: account.filter(|s| !s.account.is_empty()), ..Default::default() }
    }

    /// Applique le résultat d'une demande.
    pub fn apply(&mut self, done: Done) {
        self.busy = false;
        self.message = None;
        match done {
            Done::Account(Some((saved, devices))) => {
                self.account = Some(saved);
                self.devices = devices;
                self.code_out = None;
            }
            Done::Account(None) => {
                self.account = None;
                self.devices.clear();
            }
            Done::Created { saved, rescue } => {
                self.message = Some((format!("Compte {} créé.", saved.name), false));
                self.account = Some(saved);
                self.rescue_file = Some(rescue);
            }
            Done::Code(code) => self.code_out = Some(code),
            Done::Accepted(id) => {
                self.message = Some((format!("PC {id} ajouté au compte."), false));
                self.code_in.clear();
            }
            Done::Removed(id) => {
                self.message = Some((format!("PC {id} retiré du compte."), false));
                self.devices.retain(|d| d.id != id);
            }
            Done::Recovered(saved) => {
                self.message = Some((format!("Compte {} repris : ce PC est le seul lié.", saved.name), false));
                self.account = Some(saved);
                self.rescue_key.clear();
            }
            Done::RescueForgotten => {
                self.rescue_file = None;
                self.message = Some(("Clé de secours effacée de ce PC.".into(), false));
            }
            Done::Error(e) => self.message = Some((e, true)),
        }
    }

    fn button(&mut self, ui: &mut egui::Ui, key: &str, label: &str, enabled: bool) -> bool {
        let r = ui.add_enabled(enabled && !self.busy, egui::Button::new(label));
        self.hits.insert(key.to_string(), r.rect);
        r.clicked()
    }

    fn field(&mut self, ui: &mut egui::Ui, key: &str, hint: &str, which: fn(&mut Self) -> &mut String, width: f32) {
        let r = ui.add(egui::TextEdit::singleline(which(self)).hint_text(hint).desired_width(width));
        self.hits.insert(key.to_string(), r.rect);
    }

    /// Dessine la fenêtre (si ouverte). Renvoie la demande du joueur.
    pub fn show(&mut self, ctx: &egui::Context) -> Option<Op> {
        if !self.open {
            return None;
        }
        let mut op = None;
        let mut open = true;
        egui::Window::new("Compte LEONX").open(&mut open).collapsible(false).resizable(false).default_width(460.0).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("Service :");
                self.field(ui, "url", "http://hôte:30200", |s| &mut s.url, 260.0);
                if self.button(ui, "refresh", "Vérifier", true) {
                    op = Some(Op::Refresh);
                }
            });
            ui.label(RichText::new("Sans mot de passe : chaque demande est signée par la clé de ce PC.").small().color(Color32::GRAY));
            ui.separator();
            match self.account.clone() {
                Some(a) => op = op.take().or(self.linked(ui, &a)),
                None => op = op.take().or(self.unlinked(ui)),
            }
            if let Some(path) = self.rescue_file.clone() {
                ui.separator();
                ui.colored_label(Color32::from_rgb(240, 190, 80), "Clé de secours écrite sur ce PC :");
                ui.label(RichText::new(path.display().to_string()).monospace());
                ui.label("Copiez-la hors de ce PC (clé USB, papier) : elle seule permet de reprendre le compte si vos PC sont perdus ou volés.");
                if self.confirm_forget {
                    ui.horizontal(|ui| {
                        ui.label("Vous l'avez bien copiée ailleurs ?");
                        if self.button(ui, "forget-yes", "Oui, l'effacer d'ici", true) {
                            op = Some(Op::ForgetRescue { path: path.clone() });
                            self.confirm_forget = false;
                        }
                        if self.button(ui, "forget-no", "Annuler", true) {
                            self.confirm_forget = false;
                        }
                    });
                } else if self.button(ui, "forget", "Je l'ai copiée : l'effacer de ce PC", true) {
                    self.confirm_forget = true;
                }
            }
            if self.busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("…");
                });
            }
            if let Some((m, err)) = &self.message {
                ui.colored_label(if *err { Color32::LIGHT_RED } else { Color32::LIGHT_GREEN }, m);
            }
        });
        self.open = open;
        if op.is_some() {
            self.busy = true;
            self.message = None;
        }
        op
    }

    fn linked(&mut self, ui: &mut egui::Ui, a: &Saved) -> Option<Op> {
        let mut op = None;
        ui.label(RichText::new(&a.name).size(20.0).strong());
        ui.label(RichText::new(&a.account).monospace().small().color(Color32::GRAY));
        ui.add_space(6.0);
        ui.label(format!("PC liés ({}) :", self.devices.len()));
        for d in self.devices.clone() {
            ui.horizontal(|ui| {
                let me = if d.current { " (ce PC)" } else { "" };
                ui.label(RichText::new(format!("{}…{me}", &d.id[..d.id.len().min(20)])).monospace()).on_hover_text(&d.id);
                ui.label(RichText::new(format!("ajouté le {}, dernier ticket {}", date(d.added), date(d.last_used))).small());
                if self.confirm_remove.as_deref() == Some(d.id.as_str()) {
                    if self.button(ui, &format!("remove-yes:{}", d.id), "Confirmer", true) {
                        op = Some(Op::Remove { target: d.id.clone() });
                        self.confirm_remove = None;
                    }
                    if self.button(ui, &format!("remove-no:{}", d.id), "Annuler", true) {
                        self.confirm_remove = None;
                    }
                } else if self.button(ui, &format!("remove:{}", d.id), "Retirer", self.devices.len() > 1) {
                    self.confirm_remove = Some(d.id.clone());
                }
            });
        }
        ui.add_space(6.0);
        ui.label("Ajouter un PC : sur l'autre PC, « Lier ce PC à mon compte » donne un code ; tapez-le ici.");
        ui.horizontal(|ui| {
            self.field(ui, "code", "XXXX-XXXX", |s| &mut s.code_in, 120.0);
            let ok = self.code_in.trim().len() >= 8;
            if self.button(ui, "accept", "Accepter", ok) {
                op = Some(Op::Accept { code: self.code_in.trim().to_string() });
            }
        });
        op
    }

    fn unlinked(&mut self, ui: &mut egui::Ui) -> Option<Op> {
        let mut op = None;
        ui.label("Ce PC n'est lié à aucun compte LEONX.");
        ui.add_space(4.0);
        ui.label(RichText::new("Créer un compte").strong());
        ui.horizontal(|ui| {
            self.field(ui, "name", "nom (3 à 24 lettres, chiffres, - ou _)", |s| &mut s.name, 240.0);
            let ok = leonx_protocol::account::is_account_name(self.name.trim());
            if self.button(ui, "create", "Créer le compte", ok) {
                op = Some(Op::Create { name: self.name.trim().to_string() });
            }
        });
        ui.add_space(6.0);
        ui.label(RichText::new("J'ai déjà un compte").strong());
        ui.horizontal(|ui| {
            if self.button(ui, "request", "Lier ce PC à mon compte", true) {
                op = Some(Op::Request);
            }
            if let Some(code) = &self.code_out {
                ui.label(RichText::new(code).size(22.0).monospace().color(Color32::from_rgb(255, 120, 200)));
            }
        });
        if self.code_out.is_some() {
            ui.label("Sur un PC déjà lié, ouvrez Compte LEONX, tapez ce code et cliquez Accepter (dans les 10 minutes). Puis cliquez « Vérifier » ici.");
        }
        ui.add_space(6.0);
        ui.label(RichText::new("PC perdu ou volé : clé de secours").strong());
        ui.horizontal(|ui| {
            self.field(ui, "rescue-name", "nom du compte", |s| &mut s.rescue_name, 140.0);
            self.field(ui, "rescue-key", "clé (64 caractères) ou chemin du fichier", |s| &mut s.rescue_key, 220.0);
        });
        let ok = !self.rescue_name.trim().is_empty() && !self.rescue_key.trim().is_empty();
        if self.button(ui, "recover", "Reprendre le compte (retire tous les autres PC)", ok) {
            op = Some(Op::Recover { name: self.rescue_name.trim().to_string(), key: self.rescue_key.trim().to_string() });
        }
        op
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Modifiers, PointerButton, Pos2, RawInput, Rect, Vec2};

    fn input(events: Vec<Event>) -> RawInput {
        RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 700.0))), events, ..Default::default() }
    }

    fn frame(ctx: &egui::Context, p: &mut Panel, events: Vec<Event>) -> Option<Op> {
        let mut op = None;
        let _ = ctx.run(input(events), |ctx| op = op.take().or(p.show(ctx)));
        op
    }

    fn click(ctx: &egui::Context, p: &mut Panel, key: &str) -> Option<Op> {
        for _ in 0..2 {
            frame(ctx, p, vec![]);
        }
        let pos = p.hits.get(key).unwrap_or_else(|| panic!("`{key}` absent : {:?}", p.hits.keys())).center();
        let press = |pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        let mut op = None;
        for ev in [vec![Event::PointerMoved(pos)], vec![press(true)], vec![press(false)]] {
            op = op.or(frame(ctx, p, ev));
        }
        op
    }

    fn type_in(ctx: &egui::Context, p: &mut Panel, key: &str, text: &str) {
        click(ctx, p, key);
        frame(ctx, p, vec![Event::Text(text.into())]);
    }

    fn saved() -> Saved {
        Saved { url: "http://c".into(), account: "account:0123456789abcdef0123456789abcdef".into(), name: "Alice_92".into() }
    }

    #[test]
    fn create_an_account() {
        let (ctx, mut p) = (egui::Context::default(), Panel::new("http://c".into(), None));
        p.open = true;
        assert_eq!(click(&ctx, &mut p, "create"), None, "nom vide : bouton inactif");
        type_in(&ctx, &mut p, "name", "Alice_92");
        assert_eq!(click(&ctx, &mut p, "create"), Some(Op::Create { name: "Alice_92".into() }));
        assert!(p.busy);
        assert_eq!(click(&ctx, &mut p, "request"), None, "une demande à la fois");
        p.apply(Done::Created { saved: saved(), rescue: "C:/x/secours-Alice_92.key".into() });
        assert!(!p.busy && p.account.is_some());
        // La clé de secours : effacée seulement après confirmation.
        assert_eq!(click(&ctx, &mut p, "forget"), None);
        assert_eq!(click(&ctx, &mut p, "forget-yes"), Some(Op::ForgetRescue { path: "C:/x/secours-Alice_92.key".into() }));
        p.apply(Done::RescueForgotten);
        assert!(p.rescue_file.is_none());
    }

    #[test]
    fn link_this_pc_and_recover() {
        let (ctx, mut p) = (egui::Context::default(), Panel::new("http://c".into(), None));
        p.open = true;
        assert_eq!(click(&ctx, &mut p, "request"), Some(Op::Request));
        p.apply(Done::Code("K7QM-2P9X".into()));
        assert_eq!(p.code_out.as_deref(), Some("K7QM-2P9X"));
        assert_eq!(click(&ctx, &mut p, "recover"), None, "champs vides");
        type_in(&ctx, &mut p, "rescue-name", "Alice_92");
        type_in(&ctx, &mut p, "rescue-key", "C:/cle.key");
        assert_eq!(click(&ctx, &mut p, "recover"), Some(Op::Recover { name: "Alice_92".into(), key: "C:/cle.key".into() }));
        p.apply(Done::Error("secours refusé".into()));
        assert_eq!(p.message, Some(("secours refusé".into(), true)));
    }

    #[test]
    fn manage_devices() {
        let (ctx, mut p) = (egui::Context::default(), Panel::new("http://c".into(), Some(saved())));
        p.open = true;
        let pc = |id: &str, current| Device { id: id.into(), added: 1_800_000_000, last_used: 0, current };
        p.apply(Done::Account(Some((saved(), vec![pc("license:aaaa", true), pc("license:bbbb", false)]))));
        // Retirer demande confirmation.
        assert_eq!(click(&ctx, &mut p, "remove:license:bbbb"), None);
        assert_eq!(click(&ctx, &mut p, "remove-yes:license:bbbb"), Some(Op::Remove { target: "license:bbbb".into() }));
        p.apply(Done::Removed("license:bbbb".into()));
        assert_eq!(p.devices.len(), 1);
        // Le dernier PC ne se retire pas.
        assert_eq!(click(&ctx, &mut p, "remove:license:aaaa"), None);
        assert!(p.confirm_remove.is_none());
        // Accepter un code.
        type_in(&ctx, &mut p, "code", "K7QM-2P9X");
        assert_eq!(click(&ctx, &mut p, "accept"), Some(Op::Accept { code: "K7QM-2P9X".into() }));
        // Un PC délié depuis ailleurs : le service le dit, la fenêtre revient à « aucun compte ».
        p.apply(Done::Account(None));
        assert!(p.account.is_none());
    }

    /// Contre un vrai service : `LEONX_E2E_COMPTES=http://127.0.0.1:PORT
    /// cargo test -p leonx-launcher -- --ignored`. Écrit les profils
    /// `e2e-L-a` et `e2e-L-b` dans le dossier LEONX (à effacer ensuite).
    #[test]
    #[ignore]
    fn real_service() {
        let url = std::env::var("LEONX_E2E_COMPTES").expect("LEONX_E2E_COMPTES");
        let (a, b) = ("e2e-L-a", "e2e-L-b");
        assert_eq!(run(Op::Refresh, &url, a), Done::Account(None));
        let Done::Created { saved, rescue } = run(Op::Create { name: "Lea_e2e".into() }, &url, a) else { panic!("création") };
        assert_eq!(saved.name, "Lea_e2e");
        assert!(rescue.exists());
        // Le PC b demande, le PC a accepte.
        let Done::Code(code) = run(Op::Request, &url, b) else { panic!("demande") };
        let Done::Accepted(pc_b) = run(Op::Accept { code }, &url, a) else { panic!("accepter") };
        let Done::Account(Some((sb, devices))) = run(Op::Refresh, &url, b) else { panic!("b lié") };
        assert_eq!(sb.account, saved.account);
        assert_eq!(devices.len(), 2);
        assert!(devices.iter().any(|d| d.current && d.id == pc_b));
        assert_eq!(acc::load(b).map(|s| s.name).as_deref(), Some("Lea_e2e"));
        // a retire b ; b le voit.
        assert_eq!(run(Op::Remove { target: pc_b.clone() }, &url, a), Done::Removed(pc_b));
        assert_eq!(run(Op::Refresh, &url, b), Done::Account(None));
        // Secours depuis b : a est délié.
        let Done::Recovered(s) = run(Op::Recover { name: "Lea_e2e".into(), key: rescue.display().to_string() }, &url, b) else { panic!("secours") };
        assert_eq!(s.account, saved.account);
        assert_eq!(run(Op::Refresh, &url, a), Done::Account(None));
        let Done::Error(e) = run(Op::Create { name: "lea_E2E".into() }, &url, a) else { panic!("doublon") };
        println!("doublon refusé : {e}");
        assert_eq!(run(Op::ForgetRescue { path: rescue.clone() }, &url, a), Done::RescueForgotten);
        assert!(!rescue.exists());
    }
}
