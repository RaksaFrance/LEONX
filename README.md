# LEONX

Framework multijoueur pour GTA VI, dans l'esprit de FiveM, **écrit entièrement en Rust** :
serveur, launcher, client et scripts.

> **État : pré-alpha.** GTA VI n'a pas de version PC ; la partie qui s'exécute *dans* le jeu
> (hooks, natives du moteur) ne peut donc pas encore exister. Tout le reste fonctionne et se
> teste avec le client de test fourni. LEONX ne contient et ne contiendra aucun fichier de
> GTA VI. Projet non affilié à Rockstar Games ni à Cfx.re.

## Ce qui marche aujourd'hui

- **Serveur dédié** : connexions TCP, pseudos, slots, tick à 20 Hz, synchronisation des
  positions avec culling par distance, console (`status`, `say`, `kick`, `start/stop/restart`).
- **API HTTP** : `/info.json` et `/players.json` (port de jeu + 1).
- **Scripts en Rust** compilés en WebAssembly et exécutés avec [wasmtime] :
  - isolés : un script n'a accès ni aux fichiers, ni au réseau, ni aux autres scripts ;
  - watchdog : une boucle infinie est coupée, la resource passe « en défaut » sans faire tomber le serveur ;
  - rechargement à chaud : `restart <resource>` dans la console.
- **Événements à la FiveM** : `playerJoining`, `playerDropped`, `chatMessage` (annulable),
  `onResourceStart/Stop`, événements réseau déclarés (`on_net`, équivalent de `RegisterNetEvent`),
  commandes, convars, minuteries.
- **Launcher LEONX** (egui) : liste de serveurs, favoris, état en ligne, joueurs, ping, connexion.
- **Scripts client** téléchargés depuis le serveur, vérifiés (SHA-256), mis en cache, isolés
  et rechargés à chaud chez les joueurs connectés.
- **Client de test** : mode interactif (chat, commandes, événements, scripts client) et bots de charge.
- **Framework de jeu `leonx-core`** (équivalent Rust de QBCore / ESX) : personnages persistants,
  argent liquide et banque, métiers avec grades et salaires, inventaire au poids, exports pour
  les autres resources. `leonx-shop` montre une resource qui s'appuie dessus.
- **Base de données** SQLite intégrée (`db::execute`, `db::query`), avec délai maximal par requête.
- **Stabilité** : les causes de crash connues de FiveM sont traitées une par une, voir
  [docs/stabilite.md](docs/stabilite.md). Commande console `perf` pour le profilage.

## Démarrage rapide

Prérequis : [Rust](https://rustup.rs) avec la cible WebAssembly.

```sh
rustup target add wasm32-unknown-unknown
```

Sous Windows avec la toolchain GNU, il faut aussi MinGW-w64 dans le `PATH`
(`winget install BrechtSanders.WinLibs.POSIX.UCRT`). Avec la toolchain MSVC, les
Visual Studio Build Tools suffisent.

```sh
cargo xtask build-resources                 # compile les scripts Rust → dist/resources/
cargo run -p leonx-server                   # démarre le serveur (lit server.toml)
cargo run -p leonx-client -- --name Alice   # client de test, dans un autre terminal
cargo run -p leonx-launcher                 # launcher graphique
cargo run -p leonx-client -- --bots 50      # test de charge
cargo test --workspace
```

Dans le client de test : un texte part dans le chat, `/tp 100 200 30` lance une commande,
`!event hello {"msg":"salut"}` envoie un événement au serveur, `!scripts` liste les
scripts client chargés, `!quit` quitte. Les commandes des scripts client (`/coords`, `/hello`)
passent avant celles du serveur.

## Écrire un script

Un script (une *resource*) est un crate Rust dans `resources/`. Il a un côté
serveur, un côté client, ou les deux. Chaque côté est compilé à part, et le code
serveur n'est jamais envoyé aux joueurs.

```toml
# resources/ma-resource/Cargo.toml
[package]
name = "ma-resource"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib"]

[features]
server = ["dep:leonx-sdk"]   # → server.wasm, exécuté par le serveur
client = ["dep:leonx-sdk"]   # → client.wasm, téléchargé par les joueurs

[dependencies]
leonx-sdk = { path = "../../crates/leonx-sdk", optional = true }
```

```rust
// resources/ma-resource/src/lib.rs
#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
leonx_sdk::resource!(server::start);

#[cfg(feature = "client")]
mod client;
#[cfg(feature = "client")]
leonx_sdk::resource!(client::start);
```

```rust
// resources/ma-resource/src/server.rs
use leonx_sdk::prelude::*;

pub fn start() {
    on("playerJoining", |e: PlayerJoining| e.player().send_chat("Bienvenue !"));

    // Seuls les événements déclarés ici sont acceptés depuis les clients.
    on_net("shop:buy", |source: Player, item: String| {
        info!("{} achète {item}", source.name());
        source.trigger("shop:bought", json!({ "item": item }));
    });
}
```

```rust
// resources/ma-resource/src/client.rs
use leonx_sdk::prelude::*;

pub fn start() {
    // Commande locale : traitée chez le joueur, rien ne part au serveur.
    command("acheter", |c| client::trigger_server("shop:buy", c.args.join(" ")));

    client::on_server("shop:bought", |data: Value| {
        client::notify(&format!("Acheté : {}", data["item"]));
    });
}
```

Ensuite : `cargo xtask build-resources`, ajoutez `"ma-resource"` à `resources` dans
`server.toml`, puis `restart ma-resource` dans la console si le serveur tourne déjà.
Les joueurs connectés reçoivent le nouveau script client sans se reconnecter.

Voir [resources/basic-commands](resources/basic-commands/src) pour un exemple complet.

### Dépendances, exports et base de données

Une resource déclare ses dépendances dans son `Cargo.toml`. Le serveur les démarre
d'abord, refuse les cycles, et redémarre les resources dépendantes quand on
redémarre une dépendance :

```toml
[package.metadata.leonx]
dependencies = ["leonx-core"]
```

Les **exports** remplacent `exports['qb-core']:GetCoreObject()` / `ESX.GetPlayerFromId` :

```rust
// dans leonx-core
export("AddMoney", add_money);   // fn add_money(a: MoneyArgs) -> Result<i64, String>

// dans une autre resource : renvoie le nouveau solde
let solde: i64 = exports::call(
    "leonx-core",
    "AddMoney",
    json!({ "id": id, "account": "cash", "amount": 100, "reason": "vente" }),
)?;
```

Base de données (SQLite, fichier `leonx.db`) : une seule instruction par appel,
paramètres liés, `ATTACH` / `PRAGMA` / `VACUUM` interdits, délai maximal
`db_timeout_ms`, alerte au-delà de 20 ms.

```rust
db::execute("UPDATE comptes SET solde = solde + ?1 WHERE nom = ?2", (100, "Alice"))?;
let lignes: Vec<Compte> = db::query("SELECT nom, solde FROM comptes", ())?;
```

### leonx-core : le framework de jeu

Les scripts QBCore et ESX sont écrits en Lua et ne peuvent pas tourner tels quels
dans LEONX. `leonx-core` en reprend les concepts en Rust :

| QBCore / ESX | leonx-core |
|---|---|
| `Player.Functions.AddMoney('cash', 100)` / `xPlayer.addMoney(100)` | export `AddMoney` |
| `Player.Functions.SetJob('police', 2)` / `xPlayer.setJob` | export `SetJob` |
| `Player.Functions.AddItem('bread', 1)` / `xPlayer.addInventoryItem` | export `AddItem`, `RemoveItem`, `HasItem` |
| `QBCore.Functions.GetPlayer(src)` / `ESX.GetPlayerFromId` | export `GetPlayerData` |
| `QBCore:Client:OnPlayerLoaded` / `esx:playerLoaded` | événement client `leonx:playerLoaded` |
| `QBCore:Player:SetPlayerData` / `esx:setAccountMoney` | événement `leonx:playerUpdated` |

Commandes joueur : `/argent`, `/inventaire`, `/job`, `/payer <id> <montant>`, `/hud`.
Commandes console : `donnerargent`, `setjob`, `donneritem`. Les métiers et objets se
définissent dans [resources/leonx-core/src/shared.rs](resources/leonx-core/src/shared.rs).

### Scripts client

À la connexion, le serveur envoie la liste des scripts client avec leur empreinte
SHA-256. Le client les télécharge sur `http://serveur:port+1/client/<nom>.wasm`,
vérifie l'empreinte, les garde en cache (`%LOCALAPPDATA%\LEONX\cache`) et les
exécute dans le même moteur isolé que le serveur. Un script téléchargé ne peut
donc rien faire sur le PC du joueur en dehors des natives client :

| Côté client (`client::…`) | Rôle |
|---|---|
| `local_player_id`, `position`, `set_position` | joueur local |
| `players` | joueurs à proximité (synchronisés) |
| `trigger_server`, `on_server` | événements réseau |
| `add_chat`, `notify`, `say` | chat et notifications |

Événements client : `playerJoined`, `playerLeft`, `chatMessage` (annulable : masque
le message), `teleported`, `tick`, `onResourceStart/Stop`.

Dans le client de test, ces natives agissent sur un joueur simulé. Le futur client
GTA VI les branchera sur le vrai personnage.

## Architecture

```
crates/
  leonx-protocol      messages réseau partagés (trames longueur + postcard binaire)
  leonx-script-host   moteur de scripts : wasmtime, ABI, watchdog, mémoire, exports
  leonx-sdk           bibliothèque des scripts (on, emit, command, Player, server…)
  leonx-server        serveur dédié : boucle de jeu, natives, réseau, HTTP, console
  leonx-client        client de test : scripts client, mode interactif et bots
  leonx-launcher      launcher LEONX (binaire `leonx`)
  xtask               cargo xtask build-resources
resources/
  basic-commands      resource d'exemple
  leonx-core          framework de jeu (argent, métiers, inventaire)
  leonx-shop          exemple de resource dépendant de leonx-core
docs/
  stabilite.md        causes de crash FiveM et protections LEONX
```

## Configuration (`server.toml`)

| Clé | Défaut | Rôle |
|---|---|---|
| `script_timeout_ms` | 500 | durée max d'un appel de script avant arrêt |
| `script_memory_mb` | 64 | mémoire max par resource |
| `slow_call_ms` | 10 | alerte au-delà de cette durée |
| `database`, `db_timeout_ms` | `leonx.db`, 250 | fichier SQLite et délai max d'une requête |
| `max_speed` | 150 | vitesse max en m/s (anti-téléportation) |
| `max_connections_per_ip` | 8 | connexions simultanées par IP (sauf locale) |
| `send_queue` | 512 | messages en attente par joueur avant déconnexion |
| `[rate_limit]` | voir fichier | débit des messages, événements et chat ; taille max d'un événement |

Le moteur de scripts est générique : le serveur lui fournit ses *natives*
(`GetPlayers`, `SetPlayerPosition`, `TriggerClientEvent`…) via le trait `Natives`.
Le futur client dans le jeu réutilisera le même moteur avec les natives de GTA VI.

## Feuille de route

- [x] Scripts côté client (téléchargés depuis le serveur, même moteur WASM)
- [x] Format binaire (postcard), culling par grille spatiale
- [x] Base de données pour les scripts
- [x] Framework de jeu (`leonx-core`), dépendances et exports entre resources
- [x] Protections contre les causes de crash connues de FiveM
- [ ] Transport UDP
- [ ] Authentification des joueurs (aujourd'hui : identifiés par leur pseudo)
- [ ] ACL et permissions (aujourd'hui : commandes admin réservées à la console)
- [ ] Entités et véhicules, propriété réseau, state bags
- [ ] Client dans le jeu, quand une version PC de GTA VI existera

## Licence

MIT

[wasmtime]: https://wasmtime.dev
