//! Polices de secours : celles déjà installées sur le PC.
//!
//! La police d'egui ne couvre que le latin et quelques symboles : le reste
//! (« ● », « → », cyrillique, chinois, coréen…) s'afficherait en carrés.
//! Plutôt que d'embarquer des Mo de polices, le launcher ajoute en secours
//! celles du système, après celles d'egui (l'apparence ne change pas) :
//!
//! - au démarrage, le groupe « base » (symboles, alphabets courants, ~3 Mo) ;
//! - les groupes lourds (chinois/japonais, coréen, indien : 5 à 20 Mo) ne
//!   sont lus que lorsqu'un texte reçu en a besoin ([`Fallbacks::ensure`]).

use eframe::egui::{self, FontData, FontDefinitions, FontFamily, FontId};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Un groupe de polices de secours.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Group {
    /// Symboles, flèches, latin étendu, grec, cyrillique, hébreu, arabe.
    Base,
    /// Chinois, japonais (idéogrammes, kana, ponctuation pleine chasse).
    Cjk,
    Korean,
    /// Écritures de l'Inde (devanagari, bengali, tamoul…).
    Indic,
}

impl Group {
    /// Le groupe qui couvre ce caractère, s'il est d'une écriture lourde.
    pub fn of(c: char) -> Option<Group> {
        Some(match c as u32 {
            0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xAC00..=0xD7FF => Group::Korean,
            0x2E80..=0x2FFF | 0x3000..=0x30FF | 0x3190..=0x9FFF | 0xF900..=0xFAFF | 0xFE30..=0xFE4F | 0xFF00..=0xFFEF
            | 0x20000..=0x3FFFF => Group::Cjk,
            0x0900..=0x0DFF => Group::Indic,
            _ => return None,
        })
    }

    /// Fichiers candidats `(chemin, index dans une collection .ttc)`, par
    /// ordre de préférence. Base : tous ceux trouvés ; sinon le premier.
    fn candidates(self) -> Vec<(PathBuf, u32)> {
        let win = std::env::var_os("WINDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows")).join("Fonts");
        let w = |f: &str| (win.join(f), 0);
        let p = |f: &str| (PathBuf::from(f), 0);
        match self {
            Group::Base => vec![
                w("segoeui.ttf"),
                w("seguisym.ttf"),
                p("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"),
                p("/usr/share/fonts/TTF/DejaVuSans.ttf"),
                p("/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf"),
                p("/System/Library/Fonts/Supplemental/Arial Unicode.ttf"),
                p("/System/Library/Fonts/Apple Symbols.ttf"),
            ],
            Group::Cjk => vec![
                w("msyh.ttc"),
                w("YuGothR.ttc"),
                w("msgothic.ttc"),
                p("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc"),
                p("/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc"),
                p("/System/Library/Fonts/PingFang.ttc"),
                p("/System/Library/Fonts/Hiragino Sans GB.ttc"),
            ],
            Group::Korean => vec![
                w("malgun.ttf"),
                p("/usr/share/fonts/truetype/nanum/NanumGothic.ttf"),
                p("/System/Library/Fonts/AppleSDGothicNeo.ttc"),
            ],
            Group::Indic => vec![
                w("Nirmala.ttc"),
                w("nirmala.ttf"),
                p("/usr/share/fonts/truetype/noto/NotoSansDevanagari-Regular.ttf"),
                p("/System/Library/Fonts/Kohinoor.ttc"),
            ],
        }
    }
}

/// Les polices de secours chargées, et celles qui restent à essayer.
#[derive(Default)]
pub struct Fallbacks {
    /// Les polices lues : (nom, données).
    loaded: Vec<(String, Arc<FontData>)>,
    /// Groupes déjà essayés (trouvés ou non) : on ne les relit pas.
    tried: Vec<Group>,
}

fn read(path: &Path, index: u32) -> Option<FontData> {
    let bytes = std::fs::read(path).ok()?;
    // Une police illisible ferait paniquer egui : on la vérifie d'abord.
    ab_glyph::FontRef::try_from_slice_and_index(&bytes, index).ok()?;
    let mut data = FontData::from_owned(bytes);
    data.index = index;
    Some(data)
}

impl Fallbacks {
    /// Lit les polices d'un groupe. Renvoie combien ont été trouvées.
    fn load(&mut self, group: Group) -> usize {
        if self.tried.contains(&group) {
            return 0;
        }
        self.tried.push(group);
        let candidates = group.candidates();
        let mut found = 0;
        for (path, index) in candidates {
            if let Some(data) = read(&path, index) {
                let name = format!("secours-{group:?}-{}", path.file_name().unwrap_or_default().to_string_lossy());
                self.loaded.push((name, Arc::new(data)));
                found += 1;
                // Base : symboles et alphabets viennent de plusieurs fichiers.
                // Les groupes lourds : un seul suffit (5 à 20 Mo chacun).
                if group != Group::Base {
                    break;
                }
            }
        }
        if found > 0 {
            tracing_log(&format!("polices de secours {group:?} : {found} chargée(s)"));
        }
        found
    }

    /// Les polices d'egui, puis celles de secours.
    pub fn definitions(&self) -> FontDefinitions {
        let mut defs = FontDefinitions::default();
        for (name, data) in &self.loaded {
            defs.font_data.insert(name.clone(), data.clone());
            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                defs.families.entry(family).or_default().push(name.clone());
            }
        }
        defs
    }

    /// Au démarrage : le groupe « base ».
    pub fn install(&mut self, ctx: &egui::Context) {
        self.load(Group::Base);
        ctx.set_fonts(self.definitions());
    }

    /// Charge les groupes lourds dont `text` a besoin (caractères absents des
    /// polices actuelles). Renvoie vrai si les polices ont changé : elles
    /// servent dès l'image suivante.
    pub fn ensure(&mut self, ctx: &egui::Context, text: &str) -> bool {
        let mut needed: Vec<Group> = Vec::new();
        for c in text.chars().filter(|c| !c.is_ascii()) {
            if let Some(g) = Group::of(c) {
                if !self.tried.contains(&g) && !needed.contains(&g) && !ctx.fonts(|f| f.has_glyph(&FontId::proportional(14.0), c)) {
                    needed.push(g);
                }
            }
        }
        let mut changed = false;
        for g in needed {
            changed |= self.load(g) > 0;
        }
        if changed {
            ctx.set_fonts(self.definitions());
        }
        changed
    }

    #[cfg(test)]
    fn loaded(&self) -> usize {
        self.loaded.len()
    }

    #[cfg(test)]
    fn lazy_tried(&self) -> Vec<Group> {
        self.tried.iter().copied().filter(|g| *g != Group::Base).collect()
    }
}

fn tracing_log(msg: &str) {
    if cfg!(debug_assertions) {
        eprintln!("{msg}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ctx: &egui::Context) {
        let _ = ctx.run(Default::default(), |_| {});
    }

    fn has(ctx: &egui::Context, c: char) -> bool {
        ctx.fonts(|f| f.has_glyph(&FontId::proportional(14.0), c))
    }

    #[test]
    fn groups() {
        assert_eq!(Group::of('中'), Some(Group::Cjk));
        assert_eq!(Group::of('の'), Some(Group::Cjk));
        assert_eq!(Group::of('한'), Some(Group::Korean));
        assert_eq!(Group::of('ह'), Some(Group::Indic));
        assert_eq!(Group::of('●'), None, "symbole : groupe de base");
        assert_eq!(Group::of('Ж'), None);
        assert_eq!(Group::of('a'), None);
    }

    #[test]
    fn a_broken_font_file_is_skipped() {
        let dir = std::env::temp_dir().join(format!("leonx-polices-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("cassee.ttf");
        std::fs::write(&bad, b"pas une police").unwrap();
        assert!(read(&bad, 0).is_none());
        assert!(read(&dir.join("absente.ttf"), 0).is_none());
        std::fs::remove_file(&bad).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    /// Avec les polices du système (passé si le PC n'en a aucune connue).
    #[test]
    fn system_fonts_fill_the_gaps() {
        let ctx = egui::Context::default();
        frame(&ctx);
        assert!(!has(&ctx, '●'), "egui seul : « ● » absent (le carré d'avant)");
        let mut fb = Fallbacks::default();
        fb.install(&ctx);
        if fb.loaded() == 0 {
            eprintln!("aucune police système connue : test passé");
            return;
        }
        frame(&ctx);
        for c in ['●', '○', '→', '★', '✓', 'Ж', 'é', 'Ω'] {
            assert!(has(&ctx, c), "« {c} » absent avec les polices de base");
        }
        // Texte latin : rien de lourd n'est lu.
        assert!(!fb.ensure(&ctx, "Mon serveur ★ RP → 32 joueurs"));
        assert!(fb.lazy_tried().is_empty());
        // Un nom en chinois : seul le groupe CJK est lu, une seule fois.
        let before = fb.loaded();
        if fb.ensure(&ctx, "LEONX 中文服务器") {
            frame(&ctx);
            assert!(has(&ctx, '中') && has(&ctx, '服'));
            assert!(fb.loaded() > before);
        }
        assert_eq!(fb.lazy_tried(), vec![Group::Cjk]);
        assert!(!fb.ensure(&ctx, "encore 中文"), "pas relu");
        if fb.ensure(&ctx, "한국어 서버") {
            frame(&ctx);
            assert!(has(&ctx, '한'));
        }
        assert_eq!(fb.lazy_tried(), vec![Group::Cjk, Group::Korean]);
    }
}
