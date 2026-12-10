//! `cargo xtask build-resources [--debug]`
//!
//! Compile chaque crate de `resources/` pour `wasm32-unknown-unknown` et
//! l'installe dans `dist/resources/<nom>/` avec son `resource.toml`.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Command;

const WASM_TARGET: &str = "wasm32-unknown-unknown";

#[derive(Deserialize)]
struct CargoToml {
    package: Package,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    #[serde(default)]
    description: Option<String>,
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

fn build_resources(debug: bool) -> Result<()> {
    let root = root();
    let mut crates = Vec::new();
    for entry in std::fs::read_dir(root.join("resources"))? {
        let dir = entry?.path();
        let manifest = dir.join("Cargo.toml");
        if manifest.exists() {
            let parsed: CargoToml = toml::from_str(&std::fs::read_to_string(&manifest)?)
                .with_context(|| manifest.display().to_string())?;
            crates.push(parsed.package);
        }
    }
    if crates.is_empty() {
        bail!("aucune resource dans {}", root.join("resources").display());
    }

    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(&root).args(["build", "--target", WASM_TARGET]);
    if !debug {
        cmd.arg("--release");
    }
    for c in &crates {
        cmd.args(["-p", &c.name]);
    }
    if !cmd.status()?.success() {
        bail!("échec de la compilation (cible installée ? `rustup target add {WASM_TARGET}`)");
    }

    let profile = if debug { "debug" } else { "release" };
    for c in &crates {
        let file = format!("{}.wasm", c.name.replace('-', "_"));
        let built = root.join("target").join(WASM_TARGET).join(profile).join(&file);
        let out = root.join("dist").join("resources").join(&c.name);
        std::fs::create_dir_all(&out)?;
        std::fs::copy(&built, out.join(&file)).with_context(|| built.display().to_string())?;
        let manifest = format!(
            "name = {:?}\nmain = {:?}\ndescription = {:?}\n",
            c.name,
            file,
            c.description.clone().unwrap_or_default()
        );
        std::fs::write(out.join("resource.toml"), manifest)?;
        println!("✓ {} → {}", c.name, out.display());
    }
    Ok(())
}
