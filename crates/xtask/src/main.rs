//! `cargo xtask build-resources [--debug]`
//!
//! Compile chaque crate de `resources/` pour `wasm32-unknown-unknown` et
//! l'installe dans `dist/resources/<nom>/` avec son `resource.toml`.
//!
//! Une resource déclare ses côtés avec des features Cargo :
//!
//! ```toml
//! [features]
//! server = []   # → server.wasm, exécuté par le serveur
//! client = []   # → client.wasm, téléchargé et exécuté par les joueurs
//! ```
//!
//! Chaque côté est compilé séparément : le code serveur n'est jamais envoyé
//! aux joueurs. Une resource sans ces features est compilée en serveur seul.
//!
//! Dépendances (démarrées avant la resource, par exemple un framework) :
//!
//! ```toml
//! [package.metadata.leonx]
//! dependencies = ["leonx-core"]
//! ```
//!
//! Le WebAssembly est optimisé pour la taille (LTO, `opt-level = "s"`,
//! symboles retirés) : les scripts client sont téléchargés par chaque joueur.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const WASM_TARGET: &str = "wasm32-unknown-unknown";
const SIDES: [&str; 2] = ["server", "client"];

#[derive(Deserialize)]
struct CargoToml {
    package: Package,
    #[serde(default)]
    features: BTreeMap<String, toml::Value>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    metadata: Metadata,
}

#[derive(Deserialize, Default)]
struct Metadata {
    #[serde(default)]
    leonx: LeonxMetadata,
}

#[derive(Deserialize, Default)]
struct LeonxMetadata {
    #[serde(default)]
    dependencies: Vec<String>,
}

struct Resource {
    name: String,
    /// Dossier source (`resources/<nom>`).
    dir: PathBuf,
    dependencies: Vec<String>,
    description: String,
    /// Côtés déclarés ; vide = serveur seul, sans feature.
    sides: Vec<&'static str>,
}

impl Resource {
    fn has(&self, side: &str) -> bool {
        if self.sides.is_empty() {
            side == "server"
        } else {
            self.sides.contains(&side)
        }
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).expect("racine du workspace").to_path_buf()
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("build-resources") => build_resources(args.iter().any(|a| a == "--debug")),
        _ => {
            eprintln!("usage : cargo xtask build-resources [--debug]");
            Ok(())
        }
    }
}

fn find_resources(root: &Path) -> Result<Vec<Resource>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(root.join("resources"))? {
        let dir = entry?.path();
        let manifest = dir.join("Cargo.toml");
        if !manifest.exists() {
            continue;
        }
        let parsed: CargoToml =
            toml::from_str(&std::fs::read_to_string(&manifest)?).with_context(|| manifest.display().to_string())?;
        found.push(Resource {
            dir: dir.clone(),
            sides: SIDES.into_iter().filter(|s| parsed.features.contains_key(*s)).collect(),
            dependencies: parsed.package.metadata.leonx.dependencies,
            name: parsed.package.name,
            description: parsed.package.description.unwrap_or_default(),
        });
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

fn build_resources(debug: bool) -> Result<()> {
    let root = root();
    let resources = find_resources(&root)?;
    if resources.is_empty() {
        bail!("aucune resource dans {}", root.join("resources").display());
    }
    let profile = if debug { "debug" } else { "release" };
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());

    // Un appel à cargo par côté, avec un dossier de build par côté : les deux
    // compilations d'un même crate produisent un fichier du même nom.
    for side in SIDES {
        let members: Vec<&Resource> = resources.iter().filter(|r| r.has(side)).collect();
        if members.is_empty() {
            continue;
        }
        let target_dir = root.join("target").join(format!("leonx-{side}"));
        let mut cmd = Command::new(&cargo);
        cmd.current_dir(&root).args(["build", "--target", WASM_TARGET]).arg("--target-dir").arg(&target_dir);
        if !debug {
            cmd.arg("--release");
            // Profil release réservé au WebAssembly : petit et rapide.
            for setting in [
                "profile.release.opt-level=\"s\"",
                "profile.release.lto=true",
                "profile.release.codegen-units=1",
                "profile.release.strip=true",
                "profile.release.panic=\"abort\"",
            ] {
                cmd.args(["--config", setting]);
            }
        }
        let mut features = Vec::new();
        for r in &members {
            cmd.args(["-p", &r.name]);
            if !r.sides.is_empty() {
                features.push(format!("{}/{side}", r.name));
            }
        }
        if !features.is_empty() {
            cmd.args(["--features", &features.join(",")]);
        }
        println!("→ côté {side} : {}", members.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", "));
        if !cmd.status()?.success() {
            bail!("échec de la compilation (cible installée ? `rustup target add {WASM_TARGET}`)");
        }
    }

    for r in &resources {
        let out = root.join("dist").join("resources").join(&r.name);
        if out.exists() {
            std::fs::remove_dir_all(&out)?;
        }
        std::fs::create_dir_all(&out)?;
        let mut manifest = format!("name = {:?}\ndescription = {:?}\n", r.name, r.description);
        if !r.dependencies.is_empty() {
            let deps: Vec<String> = r.dependencies.iter().map(|d| format!("{d:?}")).collect();
            manifest.push_str(&format!("dependencies = [{}]\n", deps.join(", ")));
        }
        for side in SIDES.into_iter().filter(|s| r.has(s)) {
            let built = root
                .join("target")
                .join(format!("leonx-{side}"))
                .join(WASM_TARGET)
                .join(profile)
                .join(format!("{}.wasm", r.name.replace('-', "_")));
            let file = format!("{side}.wasm");
            std::fs::copy(&built, out.join(&file)).with_context(|| built.display().to_string())?;
            manifest.push_str(&format!("{side} = {file:?}\n"));
        }
        std::fs::write(out.join("resource.toml"), manifest)?;
        // Fichiers streamés (modèles, textures…) : copiés tels quels, vérifiés
        // par le serveur au démarrage de la resource.
        let stream = r.dir.join("stream");
        let streamed = if stream.is_dir() { copy_dir(&stream, &out.join("stream"))? } else { 0 };
        let sides: Vec<&str> = SIDES.into_iter().filter(|s| r.has(s)).collect();
        let size: u64 = sides
            .iter()
            .filter_map(|s| std::fs::metadata(out.join(format!("{s}.wasm"))).ok())
            .map(|m| m.len())
            .sum();
        let extra = if streamed > 0 { format!(", stream/ : {streamed} fichier(s)") } else { String::new() };
        println!("✓ {} [{}] {} Ko{extra} → {}", r.name, sides.join(" + "), size / 1024, out.display());
    }
    Ok(())
}

/// Copie un dossier et ses sous-dossiers ; renvoie le nombre de fichiers.
/// Les liens symboliques ne sont pas suivis (le serveur les refuserait).
fn copy_dir(from: &Path, to: &Path) -> Result<usize> {
    std::fs::create_dir_all(to)?;
    let mut count = 0;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let meta = std::fs::symlink_metadata(entry.path())?;
        let target = to.join(entry.file_name());
        if meta.file_type().is_symlink() {
            eprintln!("  ! lien symbolique ignoré : {}", entry.path().display());
        } else if meta.is_dir() {
            count += copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target).with_context(|| entry.path().display().to_string())?;
            count += 1;
        }
    }
    Ok(count)
}
