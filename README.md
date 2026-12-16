# LEONX

Framework multijoueur pour GTA VI, dans l'esprit de FiveM, **écrit entièrement en Rust** :
serveur, launcher, client et scripts.

> **État : pré-alpha.** GTA VI n'a pas de version PC ; la partie qui s'exécute *dans* le jeu
> (hooks, natives du moteur) ne peut donc pas encore exister. Tout le reste fonctionne et se
> teste avec le client de test fourni. LEONX ne contient et ne contiendra aucun fichier de
> GTA VI. Projet non affilié à Rockstar Games ni à Cfx.re.

## Ce qui marche aujourd'hui

- **Serveur dédié** : connexions QUIC sur UDP chiffrées (TLS 1.3), pseudos, slots, tick à 20 Hz, synchronisation des
  positions avec culling par distance, console (`status`, `say`, `kick`, `start/stop/restart`).
- **API HTTP** : `/info.json` et `/players.json` (port de jeu + 1).
- **Scripts en Rust** compilés en WebAssembly et exécutés avec [wasmtime] :
  - isolés : un script n'a accès ni aux fichiers, ni au réseau, ni aux autres scripts ;
  - watchdog : une boucle infinie est coupée, la resource passe « en défaut » sans faire tomber le serveur ;
  - rechargement à chaud : `restart <resource>` dans la console.
- **Événements à la FiveM** : `playerJoining`, `playerDropped`, `chatMessage` (annulable),
  `onResourceStart/Stop`, événements réseau déclarés (`on_net`, équivalent de `RegisterNetEvent`),
  commandes, convars, minuteries.
- **Launcher LEONX** (egui) : liste de serveurs, favoris, état en ligne (pastille verte, orange si le protocole diffère, rouge hors ligne ; détail au survol), joueurs, ping, connexion, compte LEONX. Polices de secours prises sur le PC (Segoe UI et Segoe UI Symbol sous Windows, DejaVu sous Linux) : symboles, flèches, cyrillique, grec, arabe… ; les polices chinoise/japonaise, coréenne et indienne (5 à 20 Mo) ne sont lues que si un nom de serveur ou un message en contient. Un test vérifie que les textes du launcher eux-mêmes n'en dépendent pas (police d'egui seule).
- **Scripts client** téléchargés depuis le serveur, vérifiés (SHA-256), mis en cache, isolés
  et rechargés à chaud chez les joueurs connectés.
- **Client de test** : mode interactif (chat, commandes, événements, scripts client) et bots de charge.
- **Framework de jeu `leonx-core`** (équivalent Rust de QBCore / ESX) : personnages persistants,
  argent liquide et banque, métiers avec grades et salaires, inventaire au poids, exports pour
  les autres resources. `leonx-shop` montre une resource qui s'appuie dessus.
- **Entités et véhicules** créés par le serveur seulement, avec propriété réseau (le
  conducteur, sinon le joueur le plus proche simule l'entité), places validées par le
  serveur, verrouillage, et *state bags* répliqués (équivalent de `Entity(x).state` et
  `GlobalState`). `leonx-vehicles` en donne un exemple complet.
- **PNJ synchronisés** : tâches (promenade, aller à, suivre), simulés par le joueur le plus
  proche ou par le serveur, positions contrôlées selon la tâche, santé décidée par le serveur.
- **Combat et armes** vérifiés par le serveur : armes données par les scripts seulement,
  cadence, munitions, portée et position de la cible contrôlées, dégâts calculés par le
  serveur, événement `weaponDamage` annulable. `leonx-armes` en donne un exemple.
- **Dégâts des véhicules** décidés par le serveur. Les tirs sont vérifiés et les chocs
  sont déduits des positions. Moteur détruit : le véhicule roule au pas. Carrosserie
  détruite : il explose, et seul le serveur peut créer une explosion.
- **Interface (NUI) sans navigateur** : panneaux décrits en Rust (HUD, menus, formulaires),
  dessinés par le client. Pas de CEF, donc pas d'injection HTML. Échap rend toujours la
  main, et les panneaux d'une resource plantée disparaissent.
- **Chat vocal** relayé par le serveur, qui choisit seul les auditeurs : proximité (3 portées),
  radio et appels attribués par les scripts serveur. Débit limité à part. Côté client : Opus en Rust pur,
  micro et haut-parleur, touche ou détection de voix, suppression d'écho et de bruit, tampon de gigue et FEC, voix 3D, effets radio et téléphone. `leonx-voix` en donne un exemple.
- **Streaming d'assets** : dossier `stream/` des resources, vérifié par le serveur,
  téléchargé en arrière-plan par les joueurs avec reprise et cache vérifié.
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
cargo deny check                            # failles connues et licences des dépendances
```

`cargo deny` s'installe avec `cargo install cargo-deny --locked`. Il compare
chaque bibliothèque utilisée par LEONX à la base de failles RustSec, vérifie les
licences (compatibles MIT) et refuse les sources inconnues ; les exceptions sont
dans `deny.toml`, chacune avec sa raison. GitHub fait la même chose à chaque push
(`.github/workflows/ci.yml` : compilation, scripts WebAssembly, tests sous
Windows) et chaque nuit pour les dépendances : une faille publiée après coup est
signalée sans attendre le prochain push.

Dans le client de test : un texte part dans le chat, `/pos` lance une commande (`/tp` demande la permission `command.tp`),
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
Commandes d'administration (console, ou joueurs ayant la permission `command.<nom>`) :
`donnerargent`, `setjob`, `donneritem`. Les personnages sont liés à l'identifiant
`license:…` du joueur, pas à son pseudo. Les métiers et objets se
définissent dans [resources/leonx-core/src/shared.rs](resources/leonx-core/src/shared.rs).

### Identité, permissions et bannissements

**Identité.** Au premier lancement, le client crée une clé Ed25519 dans
`%APPDATA%\LEONX\identity.key`. L'identifiant du joueur est
`license:` + l'empreinte de sa clé publique (comme le `license:` de FiveM). À chaque
connexion, le serveur envoie un défi aléatoire que le client signe : personne ne
peut prendre l'identifiant d'un autre sans voler son fichier de clé, et une
signature interceptée ne resservira pas. Le pseudo n'est qu'un affichage. La signature est aussi
liée à la session chiffrée (voir « Réseau » plus bas).

Le joueur voit son identifiant à la connexion et avec `!id`. Pour tester
plusieurs comptes sur un même PC : `leonx-client --profile bob`.

**Comptes LEONX.** Sans compte, l'identité d'un joueur est la clé de son PC :
sur un autre PC, il repart de zéro. Un **compte LEONX** regroupe les clés de
tous ses PC. Il est tenu par le service `leonx-comptes`, un seul pour toute une
communauté de serveurs (l'équivalent du compte Cfx.re de FiveM).

- **Dans le launcher** : le bouton « Sans compte LEONX » (en haut à droite)
  ouvre la fenêtre **Compte LEONX**. L'adresse du service est reprise du
  serveur sélectionné. Sans compte, on y crée un compte, on lie ce PC par
  code ou on reprend un compte avec la clé de secours. Avec un compte, on
  voit ses PC, on en retire un (après confirmation ; jamais le dernier) et
  on accepte le code d'un nouveau PC. Après la création, la fenêtre montre
  où est la clé de secours et propose de l'effacer une fois copiée. Un
  serveur qui exige un compte grise « Se connecter » tant que ce PC n'en a
  pas. Le launcher passe au client son profil et le service
  (`leonx --profile bob` pour un autre profil). Les mêmes actions existent
  en commandes dans le client de test :
- **Pas de mot de passe.** Chaque demande au service est signée par la clé du
  PC. Rien de secret ne passe sur le réseau, et il n'y a pas de mot de passe
  à voler ni à deviner.
- **Créer un compte** : `!compte creer <nom>` (client lancé avec
  `--comptes http://hôte:port`). Le client écrit aussi une **clé de
  secours** (`secours-<nom>.key`), à copier hors du PC puis à effacer.
- **Ajouter un PC**, comme pour WhatsApp Web :
  1. sur le nouveau PC, `!compte demande` donne un code (valable 10 minutes) ;
  2. sur un PC déjà lié, `!compte accepter <code>`.

  Le code seul ne sert à rien : il faut la signature d'un PC déjà lié.
- **Gérer ses PC** : `!compte` liste les PC du compte, et
  `!compte retirer <license:…>` en retire un. 10 PC au plus par compte.
- **PC perdu ou volé** : `!compte secours <nom> <clé de secours>` lie ce PC
  et retire tous les autres.
- **À la connexion**, le client demande au service un **ticket signé**
  (valable 24 h) et le joint à sa réponse au défi. Le serveur de jeu le
  vérifie avec la clé publique du service, sans l'appeler : un service en
  panne n'empêche pas d'entrer avec un ticket déjà délivré. Le ticket ne
  sert qu'avec la clé du PC pour lequel il a été délivré.
- **En jeu, le pseudo est le nom du compte**, quel que soit le pseudo
  demandé. Le serveur le renvoie au client, qui l'affiche (« pseudo
  remplacé par le nom de votre compte LEONX »), et le launcher montre le
  nom du compte à la place du champ pseudo. Le compte ne peut pas être
  connecté deux fois (depuis deux PC) en même temps.
- **Pas d'usurpation de nom** : un serveur retient le pseudo de chaque
  compte venu chez lui (casse ignorée). Ensuite, un joueur sans compte qui
  prend ce pseudo est refusé. S'il était déjà en jeu avant la première
  venue du compte, il est expulsé quand le compte arrive. Les joueurs avec
  compte sont marqués ✓ (`!joueurs`, arrivée en jeu), `verified` dans
  `/players.json`, et dans les scripts client (`playerJoined`,
  `players()`).
- **Côté serveur de jeu** :
  - bans, groupes et `perms` acceptent `account:…` ;
  - `ban <id>` d'un joueur qui a un compte bannit son PC **et son compte**,
    donc tous ses PC ;
  - `group add <id>` donne le groupe au compte ;
  - pour les scripts, `player.account()` donne le compte et
    `player.identity()` donne le compte s'il y en a un, sinon `license:…`
    (à utiliser pour sauvegarder) ;
  - `leonx-core` rattache le personnage d'un PC au compte à la première
    connexion avec ce compte.

```toml
# server.toml
[accounts]
public_key = "721c…3221"   # affichée par leonx-comptes au démarrage
required = false            # true : refuser les joueurs sans compte
url = "http://comptes.exemple.fr:30200"
```

Service : `leonx-comptes comptes.toml` (voir [comptes.toml](comptes.toml)).
Il garde ses comptes dans SQLite et limite les demandes par adresse IP :
5 créations et 5 secours par heure, 20 demandes de code par heure.

Essai : un compte créé sur un PC, puis lié à un second PC par code. Les deux
PC retrouvent le même personnage (1277 $ après un don de 777 $ sur l'un). Une
seconde connexion simultanée est refusée. `ban account:…` refuse les deux
PC. Après `!compte secours` depuis un troisième PC, celui-ci retrouve le
personnage, et l'ancien PC se connecte sans compte. Dans le launcher, les
mêmes étapes (création, code, retrait, secours, nom déjà pris) passent
contre un vrai service ; les captures montrent la fenêtre sans compte, avec
l'adresse reprise du serveur, puis avec le compte et ses PC ; le PC lié
entre sur un serveur `required = true`, l'autre est refusé. Pseudo : un
joueur sans compte entré sous « Lea_e2e » est expulsé quand le compte
Lea_e2e arrive (connecté avec `--name Pseudo`, il apparaît sous Lea_e2e) ;
il est ensuite refusé sous « lea_E2E », et un autre joueur voit
« Lea_e2e ✓ ».

**Permissions** (équivalent des ACE de FiveM), dans `server.toml` :

```toml
[permissions.groups.moderator]
allow = ["command.kick", "command.tp"]

[permissions.groups.admin]
inherits = ["moderator"]
allow = ["command", "leonx"]   # `command` accorde command.kick, command.ban…
deny = []                      # un deny l'emporte toujours

[permissions.players]
"license:0123456789abcdef0123456789abcdef01234567" = ["admin"]
```

Ou en jeu, depuis la console : `group add <id|license> admin` (enregistré en base).

Dans un script :

```rust
// Réservée aux joueurs ayant `command.heal` (vérifié par le serveur) :
command_restricted("heal", |c| c.reply("Soigné."));

if player.is_allowed("leonx.vip") { … }   // IsPlayerAceAllowed
let id = player.license();                 // à utiliser pour sauvegarder
player.ban("triche", Some(3600), "anticheat")?;
```

**Console.**

| Commande | Rôle |
|---|---|
| `ban <id\|license> [raison]` | bannissement définitif |
| `tempban <id\|license> <30m\|2h\|7d> [raison]` | bannissement temporaire |
| `unban <license>`, `bans` | lever un bannissement, liste |
| `group add\|remove <id\|license> <groupe>`, `groups` | gérer les groupes |
| `perms <id\|license> [permission]` | groupes d'un joueur, tester une permission |

La resource `leonx-admin` donne les mêmes outils en jeu aux joueurs autorisés :
`/kick`, `/ban <id> [30m|perm] [raison]`, `/unban`, `/goto`, `/bring`, `/annonce`,
`/groupes`. Un joueur ayant `leonx.immune` ne peut être sanctionné que depuis la console.

**Limites actuelles.**
- Sans compte LEONX, l'identité est une clé par PC : un joueur banni peut
  créer une nouvelle clé. Le bannissement vise donc aussi son IP (sauf
  127.0.0.1). Avec un compte, il vise tous ses PC. Mais créer un autre compte
  reste gratuit : le service ne limite les créations que par adresse IP.
  Pour s'en protéger, mettez `required = true` et bannissez les comptes.
- La première connexion à un serveur fait confiance à son empreinte (comme SSH) :
  sur un réseau piégé dès ce moment-là, le joueur peut tomber sur un faux serveur.
  Comparez l'empreinte avec celle donnée par l'administrateur (le launcher l'affiche).

### Réseau : QUIC sur UDP, chiffré

Le jeu passe par **QUIC** ([quinn]), sur le port UDP `port` (30120 par défaut).
Le port TCP `port + 1` sert l'API HTTP et les scripts client. **Ouvrez donc
30120/UDP et 30121/TCP** dans le pare-feu ou la box.

- **Deux canaux sur une même connexion.** Un flux fiable et ordonné pour ce qui
  ne doit pas se perdre (chat, événements, entités, places), et des
  datagrammes pour les positions et les snapshots. Un paquet de position perdu
  n'est pas renvoyé : le suivant le remplace 50 ms plus tard, sans bloquer le
  reste (avec TCP, un seul paquet perdu retardait tout). Les datagrammes arrivés
  en retard sont écartés, et un snapshot trop gros est découpé pour tenir dans
  un paquet.
- **Chiffrement TLS 1.3.** Tout est chiffré, mot de passe du serveur compris.
- **Identité du serveur.** Au premier lancement, le serveur crée
  `leonx-server.key` (certificat et clé, à garder et à sauvegarder) et affiche
  son empreinte. Le client retient l'empreinte d'un serveur à la première
  connexion (`%APPDATA%\LEONX\known_servers.txt`, comme `known_hosts` de SSH)
  et refuse ensuite un serveur qui en présente une autre. Si vous changez la clé
  du serveur, les joueurs devront retirer la ligne correspondante.
- **Authentification liée à la session.** La signature du joueur couvre aussi
  une valeur tirée des clés de la session chiffrée : un intermédiaire qui
  relaierait le défi ne pourrait pas réutiliser la réponse.
- **Protections.** L'adresse du client est vérifiée avant toute connexion
  (« retry » QUIC : pas d'usurpation d'IP ni d'amplification). Un client
  n'ouvre qu'un seul flux, ses tampons sont bornés, et les datagrammes invalides
  comptent comme abus. Un joueur qui ne répond plus pendant 15 s est retiré.

### Entités, véhicules et state bags

Sur FiveM, n'importe quel client peut faire apparaître un véhicule, ce qui ouvre
la porte au spam d'entités et aux modèles piégés. Sur LEONX, **seul le serveur
crée des entités** : le client demande, un script serveur décide.

```rust
// Serveur
let car = entities::create_vehicle("sultan", pos, 90.0)?;   // quota + modèle vérifiés
car.state().set("plate", "LX00042");                       // répliqué aux clients proches
car.set_locked(true);
player.put_in_vehicle(car, 0)?;                             // place 0 = conducteur
global_state().set("vehicles", 12);

// Client
if let Some(v) = entities::closest_vehicle(client::position(), 10.0) {
    client::enter_vehicle(v.entity(), 1);                   // le serveur valide
}
let plate: Option<String> = car.state().get("plate");
```

- **Propriété réseau** : l'entité est simulée par son conducteur, sinon par son
  propriétaire actuel s'il est encore proche, sinon par le joueur le plus proche.
  Seul ce joueur peut en envoyer la position, et le serveur vérifie la vitesse
  (`max_vehicle_speed`) : au-delà, le véhicule est replacé.
- **Portée** : chaque joueur ne reçoit que les entités à moins de `cull_distance`
  (`entityStreamIn` / `entityStreamOut` côté client).
- **Places** : le serveur refuse une place occupée, un véhicule verrouillé
  (state bag `locked`) ou trop loin (`enter_distance`). Événements
  `enteredVehicle` et `leftVehicle` des deux côtés.
- **State bags** : écrits par le serveur, en lecture seule côté client. Au plus
  128 clés par sac, 64 caractères par clé, 16 Ko par valeur. Événement client
  `stateBagChanged`.
- Les entités d'une resource sont supprimées quand elle s'arrête : pas de
  véhicules fantômes après un `restart`.

Natives serveur : `CreateEntity`, `DeleteEntity`, `GetEntity`, `GetEntities`,
`SetEntityPosition`, `SetState`, `GetState`, `SetPedIntoVehicle`,
`TaskLeaveVehicle`, `GetVehiclePedIsIn`. Côté client : `GetEntities`,
`GetEntity`, `GetState`, `EnterVehicle`, `LeaveVehicle`, `GetLocalVehicle`.

### PNJ

Un PNJ est une entité de type `ped`, créée par le serveur comme les véhicules.
Le serveur lui donne une **tâche** et décide de sa **santé** ; le joueur le plus
proche le fait bouger.

```rust
let vendeur = entities::create_ped("s_m_m_shopkeeper", comptoir, 180.0)?; // immobile
let passant = entities::create_ped("a_m_y_hipster", pos, 0.0)?;
passant.set_task(&PedTask::Wander { center: None, radius: 40.0, speed: None })?;
chien.set_task(&PedTask::FollowPlayer { player: p.0, distance: Some(2.0), speed: None })?;
taxi.set_task(&PedTask::GoTo { target, speed: Some(4.0) })?; // → événement `pedTaskDone`
cible.set_health(0)?;                                          // → événement `pedDied`
```

- **Tâches** : `Idle` (reste sur place), `GoTo`, `Wander` (promenade dans un
  disque), `FollowPlayer`. Elles sont répliquées aux joueurs proches
  (événement client `pedUpdated`).
- **Simulation** : le joueur propriétaire exécute la tâche et envoie les
  positions. Quand personne n'est à portée, **le serveur la simule lui-même**
  (deux fois par seconde) : un passant continue sa promenade et un PNJ envoyé
  quelque part y arrive, même sans joueur à côté. Sur FiveM, un PNJ sans
  propriétaire se fige ou disparaît.
- **Anti-triche** : chaque position est comparée à la tâche. Un vendeur (`Idle`)
  ne quitte pas son comptoir, un passant reste dans sa zone, un PNJ en route ne
  s'éloigne pas de sa destination, un PNJ mort ne bouge plus. Une position
  impossible est refusée et le PNJ est replacé, même si elle vient de son
  propriétaire. La vitesse est bornée (`max_ped_speed`).
- **Santé et mort** décidées par le serveur seulement (`SetPedHealth`).
- **Quota** : `max_peds` (512 par défaut), en plus des quotas d'entités.
- Les positions de toutes les entités qu'un joueur simule partent en un seul
  message par tick : 20 PNJ ne déclenchent pas l'anti-flood.

`leonx-pnj` en donne un exemple : un vendeur, quatre passants et `/pnj`, un PNJ
de compagnie (`/pnj stop | suivre | promener | aller <x> <y> | tuer | info`).

Natives serveur : `SetPedTask`, `SetPedHealth` (et `GetEntity`, qui renvoie
santé et tâche).

### Combat et armes

Sur FiveM, c'est le client qui annonce les dégâts qu'il inflige : un *mod menu*
peut se donner n'importe quelle arme, tirer sans recharger, tuer d'un coup ou
toucher un joueur à l'autre bout de la carte. Dans LEONX, **le client dit
seulement « j'ai tiré sur X »** ; le serveur vérifie tout et calcule lui-même
les dégâts.

```rust
// Serveur
p.give_weapon("pistol", 48, true)?;   // seul un script serveur donne des armes
p.set_armor(100);
p.revive(Some(spawn));                // santé au maximum, téléportation
on("weaponDamage", |e: WeaponDamage| if zone_protegee(&e) { cancel_event() });
on("playerDied", |e: PlayerDied| server::broadcast(&format!("{} est mort", e.player().name())));

// Client
weapons::select("pistol");
weapons::shoot(Some(Target::Player(id)), point_d_impact, tete);
weapons::reload();
```

Vérifications du serveur pour chaque tir :

- **Arme possédée** : donnée par un script (`GiveWeapon`), sinon refusé.
- **Cadence** et **rechargement** : impossible de tirer plus vite que l'arme
  (25 % de marge pour la latence) ou pendant le rechargement.
- **Munitions** : le chargeur et la réserve sont comptés par le serveur.
- **Portée** et **position** : la cible doit être à portée de l'arme et le
  point d'impact près de l'endroit où *le serveur* sait qu'elle se trouve.
- **Joueurs morts** : ils ne tirent pas, ne bougent pas, ne montent pas en véhicule.
- **Dégâts** calculés par le serveur (arme, tête, armure qui encaisse d'abord).
  L'événement `weaponDamage` est déclenché avant, et un script peut l'annuler.
- **Sanctions** : au-delà de `max_invalid_shots` tirs impossibles par minute,
  le joueur est expulsé. Une part de tirs à la tête anormale (80 % après 20
  touches par défaut) est signalée dans la console (visée assistée possible).

Les armes par défaut sont `unarmed`, `knife`, `bat`, `pistol`, `smg`, `carbine`,
`shotgun` et `sniper`. On les modifie, ou on en ajoute, dans `[combat.weapons]`.
Les PNJ se blessent de la même façon (événement `pedDied` avec `killer`).

Événements serveur : `weaponDamage` (annulable), `playerDied`. Événements client :
`healthChanged`, `loadoutChanged`, `shotFired` (tir d'un joueur proche, pour les effets).

Natives serveur : `GiveWeapon`, `RemoveWeapon`, `RemoveAllWeapons`, `GetWeapons`,
`GetWeaponInfo`, `GetWeaponNames`, `GetPlayerHealth`, `SetPlayerHealth`,
`SetPlayerArmor`, `RevivePlayer`. Natives client : `SelectWeapon`, `Shoot`,
`Reload`, `GetLocalWeapons`, `GetLocalHealth`.

`leonx-armes` en donne un exemple : un pistolet à l'arrivée, `/arme <nom>`
(permission `command.arme`), `/soigner`, `/armes`, un fil des morts dans le chat,
la réapparition après 5 s et une zone protégée où l'on ne peut ni blesser ni
être blessé. Dans le client de test : `!armes`, `!arme <nom>`,
`!tirer joueur|pnj <id> [tete]`, `!recharger`, et `!rafale`, qui imite un tricheur.

### Dégâts des véhicules

Chaque véhicule a une **carrosserie** et un **moteur** (1000 points chacun par
défaut), tenus par le serveur seul. Carrosserie à 0 : le véhicule est détruit
et explose. Moteur à 0 : il n'avance plus qu'au pas (`dead_engine_speed`), et
le serveur refuse les positions plus rapides.

- **Tirs** : un véhicule se vise comme un joueur (`Target::Entity`). Mêmes
  vérifications : arme, cadence, munitions, portée (avec la taille du
  véhicule en plus). Pas de tir « à la tête » sur un véhicule. L'événement
  `weaponDamage` (champ `vehicle`) peut annuler les dégâts.
- **Chocs** : le client n'annonce aucun dégât. Le serveur les déduit des
  positions du véhicule : une perte de vitesse brutale (plus de 10 m/s en
  moins de 0,7 s, bien au-delà d'un freinage) abîme le véhicule. Au-delà de
  15 m/s, les occupants sont blessés, d'un coup, une fois le choc terminé. Un
  choc à 30 m/s coûte 500 points au véhicule et 120 aux occupants. Un tricheur
  ne peut ni abîmer le véhicule d'un autre, ni réparer le sien.
- **Explosions** : seul le serveur en crée (véhicule détruit, ou script avec
  `vehicles::explosion`). Elles blessent joueurs, PNJ et véhicules dans un
  rayon de 8 m, avec des dégâts qui décroissent jusqu'au bord. Un véhicule
  détruit par une explosion explose à son tour, 32 fois au plus d'affilée.
- **Épaves** : immobiles. Personne ne peut y monter (scripts compris), et
  leurs occupants en sont éjectés.

```rust
voiture.repair()?;                          // RepairVehicle
voiture.set_vehicle_health(None, Some(0))?; // moteur en panne
voiture.set_invincible(true)?;              // garage, exposition
voiture.explode()?;
vehicles::explosion(pos, None, None)?;      // rayon et dégâts par défaut
on("vehicleDestroyed", |e: VehicleDestroyed| { /* épave à retirer */ });
```

Événements serveur : `vehicleDamaged` (cause : arme, `collision` ou `explosion`),
`vehicleDestroyed`, `explosion`. Événements client : `vehicleUpdated`, `explosion`.
`leonx-vehicles` ajoute `/reparer` (permission `command.reparer`) et `/etat`, et
retire les épaves après 30 s. Pour tester avec le client de test :
`!tirer vehicule <id>`, `!foncer <m/s>`, `!stop` (arrêt net) et `!cercle`.

### Interface (NUI)

L'interface de FiveM (NUI) est une page web dans un navigateur intégré (CEF).
C'est une des premières causes de crash : processus CEF qui grossit jusqu'au
« out of memory ». C'est aussi la cause de la souris bloquée à l'écran quand
un script oublie de rendre le focus, et de failles XSS : un pseudo ou un
message de chat contenant du HTML s'exécute chez tous les joueurs.

LEONX n'a **pas de navigateur**. Un script client décrit des **panneaux** en
Rust (textes, boutons, champs de saisie, barres, images streamées), et le
client les dessine lui-même.

```rust
use leonx_sdk::ui::{Anchor, Node, Panel, UiEvent};

// HUD : affichage seul, sans focus.
ui::show(&Panel::new("hud").anchor(Anchor::TopRight)
    .text(format!("{} $", argent))
    .node(Node::progress(poids, "Poids")))?;

// Menu : prend clavier et souris.
ui::show(&Panel::new("boutique").title("Supérette").focus(true)
    .node(Node::input("quantite", "Quantité", "1"))
    .button("acheter:pain", "Pain — 5 $")
    .button("fermer", "Fermer"))?;

ui::on(|e: UiEvent| match (e.kind.as_str(), e.id.as_deref()) {
    ("click", Some("fermer")) => { ui::hide("boutique"); }
    ("click", Some(id)) => { /* e.values["quantite"] : ce que le joueur a tapé */ }
    ("closed", _) => { /* Échap */ }
    _ => {}
});
```

- **Pas d'injection** : il n'y a ni HTML ni JavaScript. Un texte est affiché tel quel.
- **Focus** : un seul panneau a le clavier et la souris, et seul ce panneau
  reçoit les clics. **Échap le ferme toujours**, quoi que fasse le script.
  Quand il se ferme, le focus revient au panneau précédent.
- **Isolation** : une resource ne voit et ne modifie que ses propres panneaux,
  et reçoit seulement leurs événements.
- **Nettoyage** : les panneaux d'une resource arrêtée ou en défaut disparaissent
  dans la seconde. Un script planté ne laisse pas de menu bloqué.
- **Limites** :
  - 16 panneaux par resource ;
  - 400 éléments et 8 niveaux d'imbrication par panneau, 64 Ko au plus ;
  - textes de 1000 caractères au plus ;
  - 30 mises à jour par seconde par resource, les suivantes sont ignorées avec
    un avertissement.
- **Mise à jour** : montrer à nouveau un panneau le met à jour, et ce que le
  joueur a tapé est conservé. S'il n'a pas changé, rien n'est refait.
- **Images** : seulement des fichiers png ou jpg streamés par une resource
  (dossier `stream/`).

Exemples : `leonx-core` affiche un HUD (nom, métier, argent, poids ; `/hud` pour
le masquer). `leonx-shop` ouvre un menu d'achat avec `/boutique`, et le serveur
garde les prix et valide chaque achat. Dans le client de test : `!ui` affiche
les panneaux en texte, `!clic <bouton>`, `!saisir <champ> <texte>`, `!echap`.

#### Rendu graphique

Les panneaux sont dessinés avec [egui] par `leonx_ui::draw` (option `egui`
du crate `leonx-ui`). Ce code ne dépend que d'un contexte egui : le même
servira dans le jeu, au-dessus de l'image de GTA VI, avec un moteur de rendu
egui pour Direct3D.

- **Placement** : chaque panneau est ancré à un coin, à un bord ou au
  centre de l'écran, à 16 points du bord, dans un cadre sombre translucide.
  Le panneau qui a le focus a un liseré bleu et passe au premier plan.
- **Éléments** :
  - titre, textes colorés selon leur style ;
  - champs de saisie, bornés à leur longueur, caractères de contrôle retirés ;
  - barres de progression, séparateurs ;
  - boutons pleine largeur dans un menu, côte à côte dans une rangée ;
  - images streamées : png ou jpg, 2048 × 2048 au plus, décodées une seule
    fois. Une image illisible est remplacée par un texte.
- **Souris et clavier** : seul le panneau qui a le focus réagit. Le HUD et
  les menus du dessous sont dessinés mais inertes, et un bouton désactivé
  ne réagit pas. **Échap** ferme toujours le panneau qui a le focus.
- **Le dessin ne décide rien** : il renvoie des actions (clic, saisie,
  Échap). Le client les applique à son état d'interface avec les mêmes
  règles que `!clic`, `!saisir` et `!echap`, puis prévient la resource.
- **Client de test** : `leonx-client --fenetre` ouvre une fenêtre de
  1280 × 720. Les panneaux y sont dessinés au-dessus d'un fond qui tient la
  place du jeu, avec une ligne d'état en bas (serveur, position). Le
  terminal reste actif. `!capture <fichier.png>` enregistre la fenêtre.
  Fermer la fenêtre quitte le client.
- **Polices** : comme le launcher, la fenêtre prend en secours les polices
  du PC (symboles, cyrillique, grec, arabe…). Les polices chinoise/japonaise,
  coréenne et indienne ne sont lues que lorsqu'un panneau, un champ en
  cours de saisie ou la ligne d'état en montre. Module partagé :
  `leonx_ui::fonts`, et `Painter::with_system_fonts()`.
- **Chat** en bas à gauche : les messages restent 10 s puis s'effacent.
  **T** ou **Entrée** ouvre la saisie (sauf quand un menu a le focus),
  **Entrée** envoie, **Échap** ferme sans envoyer (le menu derrière reste
  ouvert), **↑ / ↓** rappellent les lignes déjà envoyées. Chat ouvert, on remonte
  dans les 100 derniers messages (molette, **Page préc. / Page suiv.**) ;
  la liste reste collée en bas quand un message arrive, sauf si on relit
  plus haut (« Revenir en bas » apparaît). Test : `!chat
  ouvrir|fermer|haut|bas`. Un message jeté par l'anti-spam du serveur
  n'est plus perdu en silence : l'auteur reçoit « Message non envoyé :
  vous écrivez trop vite » (un avis par seconde au plus). Les refus
  s'oublient avec le temps (`violations_forgiven_per_sec`, 1 par seconde) :
  coller 10 lignes toutes les 10 s n'expulse jamais, alors qu'avant, 100
  refus cumulés sur la soirée suffisaient. À mi-chemin de l'expulsion,
  l'avis ajoute « Ralentissez, sinon vous serez expulsé pour flood ». Essai :
  5 messages/s sans arrêt, prévenu puis expulsé au bout d'une minute ; un
  robot à 1000/s l'est en moins de 0,2 s. **Messages répétés** : un même
  message (casse, espaces et ponctuation ignorés : « ACHETEZ !!! » =
  « achetez ») passe au plus 2 fois par minute (`chat_repeat_max`,
  `chat_repeat_window_secs`). Les suivants sont refusés avec un avis, sans
  compter comme flood ; les `/commandes` ne sont pas filtrées. Essai : 6 fois
  « Venez sur MON serveur RP !!! » toutes les 3 s, plus une variante en
  minuscules : 2 acceptés, 5 refusés ; la suite de la conversation et 3
  `/me` d'affilée passent. Une ligne tapée
  part comme dans le terminal : texte → chat, `/cmd` → commande. Les
  arrivées et départs sont ceux que le serveur annonce.

Essai : HUD de `leonx-core` en haut à droite (nom, métier, argent en vert,
barre de poids), indicateur de voix en bas à gauche, `/boutique` au centre
avec ses boutons. La quantité tapée s'affiche dans le champ, et Échap
ferme la boutique en laissant le HUD. Avec un serveur nommé « ★ LEONX RP ● Москва → 中文服务器 한국어 » et le
pseudo « Лея★ », le HUD et la ligne d'état s'affichent sans carré. Chat : un second
joueur arrive, écrit « Привет ! 你好 ★ » puis `/me`, et s'en va ; tout
s'affiche dans le chat de la fenêtre, qui s'efface au bout de 10 s. Défilement :
30 messages envoyés ; chat ouvert en bas, remonté au début de deux pages,
il y reste quand un nouveau message arrive.

### Chat vocal

Sur FiveM, la voix passe par un serveur Mumble intégré. Les canaux y sont
choisis par le client : un client modifié peut rejoindre le canal radio de la
police, ou un canal de proximité à l'autre bout de la carte, et écouter. Le
serveur Mumble a aussi ses propres plantages et désynchronisations (« voix
coupée jusqu'à la reconnexion »).

Dans LEONX, la voix passe par la **même connexion QUIC** que le jeu, en
datagrammes, et **le serveur décide seul qui entend qui**. Le client ne fait
que dire sur quel canal il parle :

- **proximité** : les joueurs dans la portée choisie (`[voice] ranges`, par
  défaut chuchoter 3 m, parler 8 m, crier 20 m), avec un volume selon la distance ;
- **radio** : les joueurs du même canal, **attribué par un script serveur** ;
- **appel** : les participants d'un appel **créé par un script serveur**.

Un client sans canal radio qui prétend parler à la radio n'est entendu par
personne. La voix d'un joueur mort ou rendu muet par le serveur n'est pas relayée.

```rust
// Serveur
player.set_radio(Some(911))?;          // le script décide de l'accès
let appel = voice::start_call(&[alice, bob])?;
player.set_voice_muted(true);          // sanction
on("callEnded", |e: voice::CallEvent| { /* e.players */ });

// Client
voice::set_range(2);                   // crier (le serveur confirme)
on("voiceTalking", |e: voice::VoiceTalking| { /* e.player, e.talking, e.target */ });
```

- **Relais** : le serveur ne décode rien, il relaie des trames compressées (512
  octets au plus). Une trame perdue n'est pas renvoyée : en voix, mieux vaut
  une trame perdue qu'une trame en retard.
- **Débit** : la voix a sa propre limite (`voice_per_sec` 60, rafale 100),
  séparée du reste. Un joueur qui parle ne risque donc pas d'être expulsé pour
  ses positions. Au-delà, les trames sont jetées, puis le joueur est expulsé.
- **Appels** : un joueur est dans un appel au plus. Un appel réduit à une
  personne (raccroché, déconnexion) se termine et prévient l'autre.

#### Audio côté client (`crates/leonx-voice`)

- **Opus en Rust pur** ([opus-pure](https://crates.io/crates/opus-pure), sans
  libopus ni C) : voix mono 48 kHz, trames de 20 ms, 24 kb/s (environ 60 octets
  par trame), FEC activée (chaque paquet porte de quoi reconstruire le précédent).
- **Micro et haut-parleur** avec [cpal](https://crates.io/crates/cpal) (WASAPI
  sous Windows), toute fréquence et tout nombre de canaux (conversion en mono
  48 kHz). Sans micro, on écoute quand même.
- **Quand le micro émet** : par défaut **touche enfoncée seulement** (`ptt`) ;
  rien ne part sans un geste du joueur. Détection de voix au choix (`vad`) :
  bruit de fond suivi en continu, 300 ms gardées après la dernière syllabe.
- **Nettoyage du micro**, activé par défaut, avant la détection de voix et
  l'encodage. Il repose sur [sonora](https://crates.io/crates/sonora), un
  portage en Rust pur du traitement audio de WebRTC, celui des navigateurs.
  - **Suppression d'écho** (AEC3) : sans casque, le son des haut-parleurs
    repart dans le micro et les autres s'entendent eux-mêmes en retard. Le
    client donne au traitement ce qu'il joue, et celui-ci l'enlève du micro. Il
    trouve lui-même le retard, jusqu'à 500 ms ; le client lui en donne une
    estimation.
  - **Suppression du bruit** (ventilateur, clavier, rue), réglable de `faible`
    (~6 dB) à `max` (~21 dB) ; `moyen` (~12 dB) par défaut.
  - **Gain automatique** : un micro trop faible est remonté (+30 dB au plus),
    un trop fort limité. Il part de 0 dB et ne monte que pendant la parole :
    un joueur qui se tait n'envoie pas son bruit amplifié.
  - Un filtre passe-haut enlève le souffle grave et le ronflement du secteur.
  - Si le traitement venait à planter (panique), il est coupé, le son passe
    brut et l'échec est compté : la voix ne s'arrête pas.
- **Tampon de gigue** par orateur : 60 ms de réserve au début de chaque
  prise de parole, remise dans l'ordre, trame perdue reconstruite par la FEC
  ou masquée par le codec, latence bornée à 300 ms (au-delà, les plus vieilles
  trames sont jetées).
- **Mixage** : volume décidé par le serveur (distance) × volume choisi par le
  joueur pour cet orateur (`/sourdine`), écrêtage doux quand plusieurs crient.
- **Voix 3D** (proximité) : le client place chaque voix selon la position de
  l'orateur et l'orientation du joueur (cap GTA : 0 = nord). Panoramique à
  puissance constante, la tête fait écran aux aigus sur l'oreille opposée, une
  voix derrière soi est plus sourde. Les réglages glissent d'une trame à
  l'autre : pas de clic quand on tourne la tête. Jamais une oreille muette
  (confortable au casque). La distance reste décidée par le serveur.
- **Effet radio** : bande étroite (350 - 2800 Hz), légère saturation, souffle
  de fond, clic au début de l'émission et « kshh » à la fin. Voix au centre.
- **Effet téléphone** (appels) : bande 300 - 3400 Hz, voix au centre.
- **Occlusion par les murs** (proximité) : le client teste la ligne entre
  lui et l'orateur contre des **boîtes** (centre, taille, cap), chacune d'une
  matière. Une boîte fine est un mur ; une grande est un **volume fermé**
  (pièce, garage, bâtiment) : l'un dedans et l'autre dehors, la voix est
  étouffée, tous deux dedans, elle ne l'est pas. Chaque paroi passée baisse le
  volume et coupe les aigus, et les parois s'additionnent :

  | Matière | Volume | Aigus coupés à |
  |---|---|---|
  | `verre` | −4 dB | 5000 Hz |
  | `vehicule` | −6 dB | 2500 Hz |
  | `bois` (porte) | −9 dB | 1800 Hz |
  | `placo` (cloison) | −13 dB | 1100 Hz |
  | `beton` (brique) | −22 dB | 500 Hz |
  | sur mesure | −60 à 0 dB | 100 à 16000 Hz |

  - **D'où vient la géométrie.** Il n'existe pas encore de client GTA VI à
    interroger. Ce sont donc les resources qui décrivent les murs, comme on
    décrit un intérieur personnalisé : un fichier streamé ou la native
    `AddVoiceWall`. Les collisions du jeu se brancheront au même endroit.
  - **Recherche.** Les murs sont rangés dans une grille de 16 m : une voix ne
    teste que ceux qui sont proches de sa ligne. Le calcul est refait seulement
    si quelqu'un a bougé de 10 cm ou si les murs ont changé. Au plus 20 000
    murs ; ceux d'une resource arrêtée disparaissent avec elle.
  - **Véhicules.** L'habitacle fermé est pris en compte automatiquement :
    deux joueurs dans des véhicules différents, ou l'un dedans et l'autre
    dehors, s'entendent étouffés. Ce n'est pas le cas dans le même véhicule,
    ni si son state bag `windowsOpen` vaut `true` (vitres baissées, moto).
  - **Transitions.** Volume et aigus glissent en environ 100 ms : une porte
    qui se ferme ne fait pas de clic.
- **Portes et diffraction** : une porte est une boîte posée dans l'épaisseur
  d'un mur ou d'un volume, ouverte de 0 (fermée) à 1 (grande ouverte).
  - **Tout droit.** Une ligne qui passe le mur par une porte ouverte n'est
    pas étouffée. Par une porte fermée, elle l'est selon la matière de la
    porte (`bois` : −9 dB), pas celle du mur (`beton` : −22 dB). Entrouverte,
    c'est entre les deux.
  - **Diffraction.** Quand le mur cache l'orateur, sa voix contourne le bord
    de la porte. Le détour passe par le point de l'ouverture le plus proche de
    la ligne droite. Il coûte :
    - le virage : −10 dB et des aigus coupés vers 1500 Hz pour 90°, en
      proportion de l'angle (les graves tournent mieux que les aigus) ;
    - la distance en plus ;
    - ce que laisse passer la porte (fermée, elle compte), et les murs
      éventuels de part et d'autre.
  - **Le plus fort l'emporte.** Si le détour s'entend mieux que la voix à
    travers le mur, c'est lui qu'on entend, et la voix 3D la place **à la
    porte** : on entend d'où vient vraiment le son. La traîne d'une pièce
    voisine sort aussi par sa porte.
  - **Continuité.** Face à l'ouverture, le virage est nul : on passe sans
    saut du détour à la ligne droite.
  - **Mesuré** (garage de `leonx-voix`, Bob dedans à 2 m de la porte) :
    - Alice dans l'axe de la porte : à l'air libre ;
    - Alice de biais, cachée par le béton : −3 dB (virage de 26°), au lieu
      de −22 ;
    - même endroit, porte fermée : −12 dB ;
    - même endroit, effet coupé : environ 2,5 dB plus fort que par la porte.
  - **Par plusieurs portes.** La voix peut aussi passer par une chaîne de
    portes (avec les angles de couloir, quatre passages au plus) : sortir d'une pièce, longer le couloir, entrer
    dans une autre. Chaque porte ajoute son virage et ce qu'elle laisse
    passer, et chaque coupure des aigus s'ajoute à la précédente. La voix
    semble venir de la dernière porte, celle de l'auditeur.
    - **Recherche.**
      - Les portes seules (8 au plus) sont calculées exactement.
      - Pour les chaînes, les 12 portes les plus proches du trajet sont
        reliées par leur centre. Une chaîne est abandonnée dès qu'elle perd
        6 dB de plus que le meilleur chemin trouvé.
      - Les 4 meilleures chaînes sont recalculées exactement : chaque point
        de passage est ramené là où la voix tourne vraiment, au bord de
        l'ouverture.
    - **Mesuré** (couloir posé avec `!mur` et `!porte`, Bob dans la pièce
      au sud, Alice dans celle au nord, à 10,6 m) :

      | Portes | Voix de Bob |
      |---|---|
      | aucune (deux murs de béton) | −40 dB (rien d'audible) |
      | celle de Bob seulement | −28 dB (un mur de béton reste) |
      | les deux | −16 dB, aigus coupés à 2050 Hz (deux virages, 129° en tout) |
      | les deux, celle de Bob fermée | −25 dB |

      Sans les murs, Bob s'entend à gauche, sa vraie direction. Par les
      portes, il s'entend devant Alice : la porte de sa pièce est juste là.
  - **Coût.** La recherche se fait dans la même grille que les murs, et
    seulement quand quelqu'un bouge de 10 cm. Au plus 4000 portes.
    - 10 000 recherches parmi 5000 murs et 4000 portes : moins de 1,5 s en
      debug.
    - Un étage de 20 bureaux, 20 portes et leur couloir : 0,16 ms par
      recherche en release.
  - **Outils.**
    - Client de test : `!porte <x1> <y1> <x2> <y2> [ouverture %] [matière]`
      dans un mur posé par `!mur`, et `!porte <id> <%>` pour l'ouvrir.
    - `!voix` affiche par quelles portes passe chaque voix.
    - `leonx-voix` : section `doors` de `murs.json`, et
      `/porte garage ouvrir|fermer|<%>` en jeu.
- **Couloirs** : un couloir est une ligne brisée au sol (2 à 32 points),
  d'une largeur et d'une hauteur. Il ne bloque rien, ses murs se décrivent à
  part, mais il change le chemin de la voix de deux façons.
  - **Il la guide.** En plein air, la voix s'étale dans toutes les
    directions. Dans un couloir, les parois la renvoient : elle porte mieux,
    d'autant plus que le chemin y est long, moins ce que les parois
    absorbent.
    - Gain : +10·log10(1 + L / l0) dB, où L est la longueur parcourue dans le
      couloir et l0 la taille de sa section (√(largeur × hauteur)).
    - Absorption : 1,5 × (1 − réflectivité) / la plus petite dimension, en
      dB par mètre.
    - Plafond : +6 dB.
    - Exemple : 2 m × 3 m, réflectivité 0,65 → +4,5 dB sur 10 m, +3,4 dB sur
      30 m.
  - **On en passe les angles.** Chaque point du couloir est un passage pour
    la recherche de chemin, comme une porte, mais moins coûteux : −4 dB et
    aigus coupés vers 4000 Hz pour 90° (contre −10 dB et 1500 Hz au bord
    d'une porte), car le mur d'en face renvoie la voix dans l'autre branche.
    Une chaîne peut mêler portes et angles : sortir d'un bureau, longer le
    couloir, en passer l'angle.
  - **Mesuré** dans le couloir en L de `leonx-voix` (2 m × 4 m, branches de
    15 m, murs de béton ; Bob au bout de la première branche) :

    | Alice | Voix de Bob |
    |---|---|
    | même branche, à 8 m | +4 dB sur la voix directe |
    | autre branche, à 10 m de l'angle | −3 dB par l'angle, aigus coupés à 4000 Hz, au lieu de −40 dB à travers deux murs de béton ; elle vient de l'angle, derrière Alice |
    | derrière le mur extérieur du couloir | −22 dB : le béton, pas de raccourci par l'angle |

    Dans la même branche, l'enregistrement complet ne monte que de 1,1 dB :
    les échos des parois, déjà forts dans un couloir étroit, ne passent pas
    par ce gain.
  - **Croisements.** Les croisements entre couloirs sont trouvés tout seuls,
    à l'ajout ou au retrait d'un couloir (au même étage seulement) :
    - **en T** : le bout de l'un tombe dans l'autre, même s'il s'arrête à
      son mur ;
    - **en X** : leurs axes se coupent ;
    - **bout à bout** : un L fait de deux couloirs.

    Un croisement est un passage pour la recherche de chemin. La voix s'y
    partage entre les branches, celle qui passe tout droit comme celle qui
    tourne. C'est le modèle classique des ondes guidées : la part qui va de
    la branche i à la branche j vaut 4·Si·Sj / (ΣS)², S étant la section de
    chaque branche.

    | Croisement (branches égales) | Chaque sortie |
    |---|---|
    | bout à bout (L) | 0 dB |
    | T | −3,5 dB (4/9) |
    | X | −6 dB (1/4) |

    Tourner y coûte en plus le virage d'un angle de couloir (−4 dB et
    4000 Hz pour 90°).
  - **Mesuré** : le L de `leonx-voix` a maintenant une branche sud, ce qui
    fait un T. Bob est dans le couloir principal, avant le croisement.

    | Alice | Voix de Bob |
    |---|---|
    | dans la branche sud | −4 dB par le croisement, au lieu du béton |
    | dans le couloir principal, après le croisement | +0 dB : le gain du couloir (+3,7 dB) moins la part partie dans la branche (−3,5 dB) |
    | dans la branche nord, après l'angle | −7 dB, contre −3 dB sans la branche sud |
  - **Coût.** Un quadrillage de 25 × 25 couloirs (625 croisements en X) se
    construit en 25 ms en debug, 1 ms en release.
  - **Réverbération.** Elle reste à part : pour que le couloir sonne,
    ajoutez une pièce `couloir` par branche, comme dans `murs.json`.
  - **Outils.**
    - Client de test : `!couloir <largeur> <x1> <y1> <x2> <y2> […]`.
    - `!murs` liste les croisements, et `!voix` montre le passage (« angle 1 du couloir #21 », « croisement #2 ») et le gain
      (« porte mieux (couloir) : +4 dB »).
    - Native `AddVoiceCorridor`, SDK `voice::add_corridor`, et section
      `corridors` de `murs.json`.
  - **Escaliers entre étages.** Un plancher est un mur plat (une dalle de
    béton), qui coupe la voix d'un étage à l'autre. Un **escalier** se
    décrit par ses deux paliers, au sol, et sa largeur :
    - sa cage perce les dalles au-dessus de la volée : une voix qui passe
      par la trémie n'est pas étouffée ;
    - la voix va d'un étage à l'autre par l'escalier : un angle en haut, un
      en bas, et la volée la guide comme un couloir court ;
    - le chemin se combine avec les portes, les couloirs et les croisements
      (jusqu'à 5 passages).

    Essai (`murs.json` : dalle de 30 cm sur 20 × 20 m, escalier de 8 m qui
    monte de 4 m) :

    | Alice (à l'étage) | Voix de Bob (en bas) |
    |---|---|
    | à 2 m de la trémie | −1 dB, aigus à 5,9 kHz, par l'escalier (84° de virages) |
    | à 13 m de la trémie | −4 dB, aigus à 3,3 kHz, par l'escalier (120° de virages) |
    | sans l'escalier | étouffée par la dalle de béton (test unitaire) |

    Outils : client de test `!escalier <x1> <y1> <z1> <x2> <y2> <z2> [largeur]`,
    `!dalle <x1> <y1> <x2> <y2> <z>` et `!placer <x> <y> [cap] [z]` ; native
    `AddVoiceStairs`, SDK `voice::add_stairs`, section `stairs` de
    `murs.json`. `!voix` affiche « escalier #29 (vers le bas) ».
  - **Cages d'escalier sur plusieurs étages.** Une **cage** est un puits
    vertical, décrit au sol (centre, taille, cap), avec le niveau du sol de
    chaque étage qu'il dessert (de 2 à 100 étages) :
    - le puits perce toutes les dalles qu'il traverse : par le jour de
      l'escalier, on s'entend d'un bout à l'autre ;
    - la voix entre au palier de l'étage de l'auditeur, monte ou descend le
      puits, et sort au palier de l'étage de l'orateur. Elle prend un virage
      à chaque palier, perd 1,5 dB et un peu d'aigus par étage passé (les
      volées masquent en partie le jour), et le puits la guide comme un
      couloir ;
    - l'étage d'un joueur se déduit de son altitude (oreille à 1 m du sol) ;
    - escaliers et cages sont cherchés jusqu'à 24 m autour des joueurs.

    Essai (`murs.json` : tour de 4 niveaux, dalles de béton, cage de 4 × 6 m ;
    Bob au rez-de-chaussée, à 6 m de la cage) :

    | Alice | Voix de Bob |
    |---|---|
    | au 1er, au-dessus de Bob | −20 dB par la cage, contre −22 dB à travers la dalle |
    | au 2e | −16 dB par la cage (deux dalles : −40 dB) |
    | au 3e | −15 dB par la cage (test unitaire) ; l'enregistrement est 9 dB sous celui sans murs |
    | au 3e, à 15 m de la cage | −16 dB |

    La perte suit le détour par rapport à la ligne droite : au 1er, juste
    au-dessus, le détour coûte presque autant que la dalle ; plus loin de
    la cage, la dalle l'emporte.

    Outils : client de test `!cage <x> <y> <largeur> <longueur> <cap> <sol1> <sol2> […]` ;
    native `AddVoiceStairwell`, SDK `voice::add_stairwell`, section
    `stairwells` de `murs.json`. `!voix` affiche « cage d'escalier #33 (de
    l'étage 3 à l'étage 0) ».
  - **Réverbération des cages d'escalier.** Une cage est aussi une pièce
    (de même numéro), sans rien déclarer : son puits résonne.
    - Son acoustique `cage_escalier` se déduit de sa forme (formule de
      Sabine, RT60 = 0,161·V / (S·α)) : α = 0,03 + 0,2·(1 − réflectivité),
      car le béton nu absorbe peu mais volées, rampes et ouvertures prennent
      leur part. Le pré-retard suit la largeur du puits, l'espacement des
      échos sa hauteur. Une cage de 4 × 6 m sur quatre niveaux, de
      réflectivité 0,6, donne 1,5 s ; 0,9 en donne plus de 3 s.
    - Une resource peut imposer une autre acoustique (`acoustics`, comme
      pour une pièce).
    - Dans le puits, c'est la plus petite pièce : elle l'emporte sur une
      pièce déclarée pour tout le bâtiment.
    - Depuis un étage, la traîne s'entend depuis le palier, à la hauteur de
      l'oreille, étouffée par ce qui l'en sépare (paroi, porte).

    Essai (Bob parle au rez-de-chaussée, dans le puits de la tour de test) :

    | Alice | Réverbération coupée → active |
    |---|---|
    | dans le puits, au 2e | −28,1 → −26,0 dBFS, « dans : cage_escalier (RT60 1,5 s) » |
    | au 2e, à 6 m du puits | −39,0 → −38,2 dBFS à gauche ; l'oreille droite passe du silence à −42,6 dBFS, voix audible 2,0 s au lieu de 1,5 s |

    Un test du moteur vérifie aussi que la traîne passe 15 dB plus bas
    derrière une paroi de béton du puits.
  - **Échos des volées et paliers.** Dans le puits, les premières
    réflexions ne viennent pas du sol du bas ni du plafond du haut, mais des
    paliers tout proches :
    - à chaque étage, un palier (avec le départ des volées) couvre la moitié
      du puits ; entre deux étages, un demi-palier (escalier à deux volées)
      en couvre un quart ; le reste est le jour de l'escalier ;
    - chaque plaque renvoie sa part ; ce qui passe par le jour (aller et
      retour) va rebondir sur les plaques suivantes, plus tard et plus
      faiblement, jusqu'au sol et au plafond du puits ;
    - au second ordre : l'aller-retour entre le palier du dessous et celui
      du dessus (le « flottement » des cages d'escalier), et les arêtes
      entre un mur du puits et le palier le plus proche ;
    - les quatre murs du puits renvoient la voix comme dans une pièce.

    Essai (Alice et Bob au 1er étage de la tour de test, dans le puits, à 4 m
    l'un de l'autre, réverbération coupée) :

    | Échos | Résultat |
    |---|---|
    | premier ordre | 9 échos : demi-palier du dessus à 0,9 ms (−20 dB), palier du dessous à 1,4 ms (−14 dB), murs vers 5 ms, plaques plus lointaines jusqu'à 20 ms |
    | second ordre | 27 échos (18 de plus) |
    | volume | −27,5 dBFS sans échos, −23,6 au premier ordre, −21,4 au second |

    Dans une boîte de même taille, le premier écho venait des murs, à 7 ms ;
    le sol, 5 m plus bas, vers 23 ms (le test du moteur vérifie le premier
    écho : moins de 3 ms dans le puits, plus de 6 ms dans la boîte).
  - **Échos de l'escalier simple.** Une volée seule (`Stairs`, sans pièce
    ni cage) renvoie la voix des joueurs qui sont à moins de 8 m de sa
    cage, s'il n'y a rien entre eux :
    - ses contremarches : chacune renvoie un petit écho, un peu plus tard
      que la précédente. Les écarts se resserrent vers 2 × (longueur d'une
      marche) / c, environ 2 ms. Cette suite d'échos sonne comme un
      « gazouillis » qui monte, l'écho typique d'un escalier ;
    - sa pente : au-dessus, les marches en renvoient la moitié comme un plan
      incliné (le reste est diffusé) ; en dessous, la paillasse lisse la
      renvoie entière ; seulement si le reflet tombe sur la volée ;
    - les deux escaliers les plus proches comptent, et les échos s'ajoutent
      à ceux de la pièce.

    Essai (Bob au pied de l'escalier de `murs.json`, Alice à 2,5 m,
    réverbération coupée) : 18 échos de contremarches, de 11 à 45 ms
    (−31 à −40 dB), écarts de 1,5 à 2,2 ms. À 9 m l'un de l'autre, devant
    l'escalier : 23 échos de 6,7 à 44 ms (−25 à −31 dB). Ils sont trop
    faibles pour changer le volume (−23,3 dBFS avec ou sans) : c'est la
    couleur de la voix qui change.
  - **Réverbération de l'escalier simple.** La volée est aussi une petite
    pièce : sa largeur, sa longueur (paliers compris), du sol du bas jusqu'à
    2,5 m au-dessus du palier du haut. Sa traîne vient de sa forme (Sabine,
    comme pour une cage d'escalier) : environ 0,7 à 0,8 s pour une volée de
    1,5 m de large et 3 à 4 m de haut avec `reflect` 0,6, et 0,4 s avec
    `reflect` 0,1. `GetVoiceRoom` la nomme `escalier`.
    - **Escalier ouvert (par défaut).** Il ne résonne que hors de toute
      pièce : dans une salle déclarée, c'est la salle qui sonne.
    - **Cage fermée.** Avec `acoustics` (comme pour une pièce), l'escalier
      devient une pièce à part entière, même dans une autre (la plus petite
      l'emporte).
    - **Dans la volée.** Les deux joueurs dedans entendent les deux parois
      de la cage, puis, au second ordre, l'écho battant de l'une à l'autre.
      Les marches et la paillasse font le sol et le plafond.
    - **Depuis ailleurs.** On entend la traîne depuis le point de la volée
      le plus proche, étouffée par les murs entre les deux.

    Essai (Bob sur l'escalier de `murs.json`, Alice 4 m plus haut sur la
    volée) : Alice est « dans : escalier », et une pièce sonne. Le niveau
    est de −25,3 dBFS avec la traîne et de −24,6 dBFS sans ; avec la
    traîne, la voix est audible tout l'enregistrement (2,00 s contre
    1,96 s). Alice à 4 m à côté, hors de la volée : « dehors », la traîne
    de l'escalier vient de sa gauche (−25,3 dBFS à gauche, −39,3 à droite).
  - **Escalier simple dans une cage d'escalier.** Un escalier (`Stairs`)
    dont le milieu de la volée est dans le puits d'une cage, entre son
    plus bas et son plus haut étage, appartient à la cage. Cela se fait
    tout seul, que la cage soit posée avant ou après, et le retrait le
    défait. Entre deux étages :
    - **sans volée déclarée** : le puits suppose toujours un demi-palier à
      mi-hauteur (escalier à deux volées) ;
    - **avec des volées déclarées** : leurs paliers qui ne sont pas au niveau
      d'un étage remplacent ce demi-palier, à leur vraie hauteur. Une volée
      droite d'un étage à l'autre n'en a aucun. Deux volées qui se
      rejoignent font un seul palier. Il couvre le puits sur la largeur de
      la volée, en travers du petit côté : 1,5 m dans un puits de 4 × 6 m,
      soit 25 %.

    Les volées gardent leurs propres échos (contremarches, pente), et le
    puits garde sa traîne. `Stairwell::flights()` donne les escaliers
    d'une cage.

    Essai (tour de test, rez-de-chaussée, Bob et Alice à 2 m l'un de
    l'autre, ordre 1) : sans volée déclarée, 7 échos, dont le dessous du
    demi-palier supposé à 1,6 ms (−19 dB). Avec
    `!escalier 83.8 -2.5 -1 83.8 2.5 3 1.5` (volée droite), cet écho
    disparaît : le premier vient du sol à 2,4 ms. Le palier du 1er,
    moins masqué, passe de −25 à −20 dB.
  - **Hors réseau.** Rien ne passe par le réseau, et la radio et le téléphone
    ne sont jamais étouffés.
- **Réverbération des pièces** (proximité) : une voix dans un garage, une
  salle de bain ou un tunnel traîne comme là-bas. Les resources décrivent les
  **pièces** (boîtes, comme les murs) avec une acoustique ; la plus petite
  pièce qui contient un joueur l'emporte (une salle de bain dans une maison).
  Une pièce ne bloque pas le son : pour une pièce fermée, on pose aussi un mur
  de même forme.

  | Acoustique | RT60 | Niveau | Pré-retard | Réflectivité |
  |---|---|---|---|---|
  | `piece` | 0,4 s | −14 dB | 4 ms | 0,45 |
  | `salle_de_bain` | 0,9 s | −9 dB | 3 ms | 0,85 |
  | `couloir` | 0,8 s | −12 dB | 8 ms | 0,65 |
  | `garage` | 1,6 s | −10 dB | 15 ms | 0,75 |
  | `entrepot` | 2,8 s | −9 dB | 30 ms | 0,7 |
  | `tunnel` | 2,2 s | −8 dB | 20 ms | 0,8 |
  | `eglise` | 3,5 s | −8 dB | 40 ms | 0,75 |
  | `cage_escalier` | 2 s (une cage : tiré de sa forme) | −8 dB | 10 ms | 0,8 |
  | sur mesure | 0,1 à 8 s | −40 à 0 dB | 0 à 100 ms | 0 à 0,95 (`reflect`) |

  - **Quelles pièces sonnent.** La voix fait sonner la pièce de l'orateur.
    Si l'auditeur est ailleurs, cette traîne lui arrive étouffée par les murs.
    La voix fait aussi sonner la pièce de l'auditeur, telle qu'elle y arrive :
    quelqu'un qui parle dehors résonne dans le garage où l'on est.
  - **Algorithme.** C'est un réseau de 8 lignes à retard bouclées (FDN). Les
    aigus s'éteignent plus vite que les graves, et la sortie stéréo est
    diffuse. Le RT60 est mesuré sous 1 kHz : à moins de 7 % du réglage.
  - **Coût.** Au plus 4 pièces sonnent à la fois. Une pièce est libérée quand
    sa traîne est éteinte.
- **Premières réflexions** : quand l'orateur et l'auditeur sont dans la même
  pièce, chacune de ses six faces (quatre murs, sol, plafond) renvoie un écho
  quelques millisecondes après la voix. Ce sont ces échos qui donnent la
  taille de la pièce, et où l'on s'y trouve : contre un mur, au milieu.
  - **Calcul** (méthode des sources images) : le reflet de l'orateur est placé
    de l'autre côté de chaque face, comme dans un miroir.
    - Le retard vient du chemin en plus, à 343 m/s.
    - Le volume vaut la réflectivité × distance directe / distance du reflet.
    - La direction est celle du reflet, placée en stéréo comme la voix 3D.
    - Les échos de plus de 150 ms sont laissés à la traîne.
  - **Couleur du son.** Les échos s'ajoutent à la voix sans la rendre beaucoup
    plus forte : ils renforcent certaines fréquences et en creusent d'autres.
    Mesuré dans une salle de bain : échos seuls à −6 dB de la voix, volume
    total +0,3 dB.
  - **Pas de clic.** Quand quelqu'un bouge, on passe de l'ancien jeu d'échos
    au nouveau en fondu, et les parois amortissent les aigus comme la traîne.
  - **Second ordre** (par défaut) : les échos qui touchent deux parois
    s'ajoutent aux six premiers, jusqu'à 24 en tout.
    - Ce sont les coins (mur puis mur voisin), les arêtes mur-sol ou
      mur-plafond, et les allers-retours entre deux murs opposés.
    - Ils reviennent plus tard, plus faibles (réflectivité²) et plus sourds
      (aigus amortis deux fois). Ils comblent le vide entre les premiers échos
      et la traîne.
    - Les échos sous −40 dB sont ignorés. Le jeu d'échos n'est recalculé en
      fondu que s'il a changé.
    - Mesuré dans la salle de bain de `leonx-voix` : 23 échos (5 + 18 ; le
      reflet du sol se confond avec les joueurs, posés au sol). Oreille
      gauche à −37,5 dBFS sans échos, −27,7 au premier ordre, −25,2 au second.
    - Réglage du joueur : `!effets ordre 1|2` dans le client de test,
      `SetVoiceEffects { reflection_order }`, `voice::set_reflection_order`
      dans le SDK. L'ordre 1 coûte moins cher.
- **Réglages du joueur** : écho, bruit et gain automatique réglables à part ;
  voix 3D et effets activables séparément, volume de
  la radio et du téléphone à part de la proximité. Rien de tout cela ne passe
  par le réseau : c'est le client qui calcule, avec ce qu'il sait déjà.
- **Paquets forgés** : un client modifié peut envoyer n'importe quels octets.
  Le décodeur les refuse sans planter (erreur ou panique rattrapée, décodeur
  réinitialisé), et aucun échantillon invalide ou démesuré n'atteint le
  haut-parleur. Testé avec 3000 paquets aléatoires.

```rust
// Client
voice::set_input_mode("vad")?;              // ou "ptt" (défaut), "off"
voice::push_to_talk(true, "radio");         // touche radio enfoncée
voice::set_player_volume(12, 0);            // je n'entends plus le joueur 12
voice::set_effects(Some(true), Some(false)); // voix 3D oui, effet radio non
voice::set_radio_volume(60);                // radio moins forte que la proximité
voice::add_wall(&voice::VoiceWall {          // un garage : volume fermé en béton
    center: Vec3::new(15.0, 0.0, 1.0), size: Vec3::new(8.0, 8.0, 4.0),
    heading: 0.0, material: json!("beton"),
})?;
voice::set_player_occlusion(12, Some(json!({ "db": -15, "cutoff": 900 })))?; // intérieur connu du script
let o = voice::occlusion(12);               // Some(Occlusion { db, cutoff, walls, via })
let porte = voice::add_door(&voice::VoiceDoor { // une porte dans le mur ouest du garage
    center: Vec3::new(11.0, 0.0, 0.1), size: Vec3::new(1.2, 0.6, 2.2), // largeur, épaisseur, hauteur
    heading: 90.0, material: None, open: 1.0,  // bois quand elle est fermée
})?;
voice::set_door_open(porte, 0.0);           // on la ferme
voice::add_room(&voice::VoiceRoom {          // le même garage résonne
    center: Vec3::new(15.0, 0.0, 1.0), size: Vec3::new(8.0, 8.0, 4.0),
    heading: 0.0, acoustics: json!("garage"),
})?;
let ici = voice::current_room();            // Some(CurrentRoom { name: "garage", rt60, .. })
voice::set_reflections_enabled(false);      // pas d'échos des parois (la traîne reste)
voice::set_processing(Some(false), Some("high"), None)?; // casque : pas d'écho ; bruit fort
let a = voice::audio();                     // a.transmitting, a.input_level, a.echo_cancel…
```

Exemple : `leonx-voix`.
- `/radio <canal>|off` ; les canaux 900 à 999 demandent `leonx.radio.services`.
- `/appel <joueur>`, `/decrocher`, `/raccrocher`.
- `/muet <joueur>` (permission `command.muet`).
- Côté client : `/portee`, `/micro vad|ptt|off`, `/sourdine <joueur> [%]`, `/volradio <%>`, `/effets 3d|radio on|off`, `/traitement echo|gain on|off`, `/traitement bruit off|faible|moyen|fort|max`, `/murs [on|off]`, `/murs reverb on|off`, `/murs echos on|off`, et un panneau qui montre qui parle.

Dans le client de test (`--audio` ouvre le micro et le haut-parleur) :
- `!micro on|off|liste|ptt|vad`, `!ptt [canal]` (touche parler) ;
- `!parler <s> [canal] [Hz|voix]` parle avec un son ou une voix de synthèse, `!parler-wav <fichier>` avec un fichier WAV, encodés en Opus ;
- `!enregistrer <fichier.wav> <s>` enregistre ce qu'on entend (niveau et fréquence affichés) ;
- `!micro-simule <s> [voix|rien] [bruit %] [écho %]` simule le micro d'un
  joueur sans casque dans une pièce bruyante : sa voix (ou rien), du bruit, et
  l'écho de ce qu'il entend 80 ms plus tard. Ce son passe par le nettoyage,
  comme un vrai micro ;
- `!traitement [on|off]`, `!echo on|off`, `!bruit off|faible|moyen|fort|max`,
  `!gain on|off` ; `!voix` donne l'atténuation de l'écho et le retard estimé ;
- `!perte <%>` simule des pertes réseau, `!volume <joueur> <%>` ;
- `!placer <x> <y> [cap]` place le joueur, `!effets 3d|radio|murs on|off`, `!volradio <%>` ;
- `!mur <x1> <y1> <x2> <y2> [matière]` pose un mur de 4 m de haut, `!piece <x1> <y1> <x2> <y2> <acoustique>` une pièce,
  `!murs` les liste, `!murs effacer`, `!effets reverb|reflexions on|off`, `!voix` liste les échos de chaque orateur ; les enregistrements donnent la durée audible (traîne comprise) ;
  `!voix` dit combien chaque orateur est étouffé et par combien de parois ;
- les enregistrements sont en stéréo et donnent le niveau de chaque oreille ;
- `!portee <n>` change la portée ;
- `!voix` affiche l'état et les compteurs ;
- `!inonder <n/s>` simule un client modifié.

### Streaming d'assets (dossier `stream/`)

Comme sur FiveM, une resource peut fournir des fichiers au jeu : modèles,
textures, cartes, sons, fichiers de données. Il suffit de les ranger dans
`resources/<nom>/stream/` ; `cargo xtask build-resources` les copie, le serveur
les publie et les joueurs les téléchargent à la connexion.

```
resources/leonx-vehicles/
  stream/
    vehicles.meta
    data/leonx_plates.json
```

**Vérifié au démarrage de la resource, avant tout téléchargement** (section
`[streaming]` de `server.toml`) :
- taille maximale par fichier (16 Mo par défaut : les textures énormes sont une
  cause classique de crash sur FiveM), par resource et pour tout le serveur ;
- nombre de fichiers par resource, extensions autorisées, noms simples ;
- liens symboliques refusés (un lien vers un fichier du serveur le publierait) ;
- **même nom de fichier dans deux resources : la seconde ne démarre pas**. Sur
  FiveM, l'une écrase l'autre en silence, ce qui donne des bugs difficiles à trouver.

**Côté joueur** :
- les fichiers sont téléchargés en arrière-plan, quatre à la fois, les petits
  d'abord, avec la progression affichée ; le jeu continue pendant ce temps ;
- un téléchargement coupé **reprend** là où il s'était arrêté ;
- chaque fichier est vérifié (SHA-256) avant d'entrer dans le cache
  (`%LOCALAPPDATA%\LEONX\cache\assets`), puis à chaque lecture : un fichier
  abîmé est supprimé et retéléchargé, au lieu de faire planter le jeu ;
- le cache est adressé par empreinte : un fichier déjà téléchargé, même pour
  un autre serveur, ne l'est pas une seconde fois. Il est plafonné à 8 Go, en
  supprimant d'abord ce qui n'a pas servi depuis longtemps.

Les scripts client lisent les fichiers texte streamés (l'équivalent de
`LoadResourceFile`) :

```rust
on("assetsReady", |_: AssetsReady| {
    let json = client::read_asset("leonx-vehicles", "data/leonx_plates.json")?;
    // …
});
```

Côté serveur, les fichiers sont servis sur `GET /assets/<empreinte>` (port
HTTP), lus sur le disque au fil de l'envoi, avec un nombre limité de
téléchargements simultanés (par IP et en tout).

Le client de test télécharge et vérifie les fichiers, mais ne les charge dans
aucun moteur : ce sera le rôle du client GTA VI, quand ses formats seront connus.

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
| `enter_vehicle`, `leave_vehicle`, `vehicle` | véhicules (validés par le serveur) |
| `entities::all`, `entities::closest_vehicle` | entités à proximité |
| `assets`, `read_asset` | fichiers streamés (liste, lecture des fichiers texte) |

Événements client : `playerJoined`, `playerLeft`, `chatMessage` (annulable : masque
le message), `teleported`, `tick`, `onResourceStart/Stop`, `entityStreamIn/Out`,
`entityOwnerChanged`, `enteredVehicle`, `leftVehicle`, `stateBagChanged`, `pedUpdated`,
`assetReady`, `assetsReady`.

Dans le client de test, ces natives agissent sur un joueur simulé. Le futur client
GTA VI les branchera sur le vrai personnage.

## Architecture

```
crates/
  leonx-protocol      messages réseau partagés (trames longueur + postcard binaire)
  leonx-net           transport : QUIC sur UDP, TLS 1.3, datagrammes, empreintes
  leonx-script-host   moteur de scripts : wasmtime, ABI, watchdog, mémoire, exports
  leonx-sdk           bibliothèque des scripts (on, emit, command, Player, server…)
  leonx-ui            interface (NUI) : panneaux, validation, focus, limites, rendu egui, polices de secours
  leonx-accounts      service de comptes `leonx-comptes` : comptes sans mot de passe, tickets signés
  leonx-voice         audio du chat vocal : Opus (Rust pur), gigue, détection de voix, écho et bruit, voix 3D, murs, réverbération, radio, micro, haut-parleur
  leonx-server        serveur dédié : boucle de jeu, natives, réseau, HTTP, console
  leonx-client        client de test : scripts client, mode interactif et bots
  leonx-launcher      launcher LEONX (binaire `leonx`), fenêtre « Compte LEONX »
  leonx-profile       identité du PC et compte LEONX, partagés par le client et le launcher
  xtask               cargo xtask build-resources
resources/
  basic-commands      resource d'exemple
  leonx-core          framework de jeu (argent, métiers, inventaire)
  leonx-shop          exemple de resource dépendant de leonx-core
  leonx-admin         modération en jeu : kick, ban, goto, bring, annonce
  leonx-vehicles      véhicules : /car, /dv, /lock, /reparer, /entrer, /sortir, /etat, plaques, épaves, stream/
  leonx-pnj           PNJ : vendeur, passants, PNJ de compagnie (/pnj)
  leonx-armes         combat : armes, mort, réapparition, zone protégée
  leonx-voix          chat vocal : radio, appels, portée, indicateur « parle »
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
| `password` | vide | mot de passe du serveur |
| `whitelist` | false | seuls les joueurs ayant `leonx.join` entrent |
| `server_key` | `leonx-server.key` | certificat et clé du serveur (créés au premier lancement, à garder) |
| `[rate_limit]` | voir fichier | débit des messages, événements, chat et voix ; taille max d'un événement ; refus avant expulsion, oubliés peu à peu ; messages répétés |
| `[permissions]` | voir fichier | groupes, héritage, membres (voir plus haut) |
| `[entities]` | voir fichier | quotas, modèles autorisés, vitesse max des véhicules et des PNJ, nombre de PNJ, distance pour monter ; `[entities.vehicles]` : santé, chocs, explosions |
| `[streaming]` | voir fichier | tailles max des fichiers streamés, extensions, téléchargements simultanés |
| `[combat]` | voir fichier | PvP, santé, armure, tolérance des tirs, sanctions, armes |
| `[voice]` | voir fichier | chat vocal : portées, portée de départ, voix des morts, taille des appels, canaux radio |

Le moteur de scripts est générique : le serveur lui fournit ses *natives*
(`GetPlayers`, `SetPlayerPosition`, `TriggerClientEvent`…) via le trait `Natives`.
Le futur client dans le jeu réutilisera le même moteur avec les natives de GTA VI.

## Feuille de route

- [x] Scripts côté client (téléchargés depuis le serveur, même moteur WASM)
- [x] Format binaire (postcard), culling par grille spatiale
- [x] Base de données pour les scripts
- [x] Framework de jeu (`leonx-core`), dépendances et exports entre resources
- [x] Protections contre les causes de crash connues de FiveM
- [x] Transport UDP (QUIC : flux fiable + datagrammes)
- [x] Authentification des joueurs (clé Ed25519, identifiant `license:…`), mot de passe, liste blanche
- [x] Permissions par groupes, commandes réservées, bannissements
- [x] Chiffrement de la connexion (TLS 1.3), empreinte du serveur retenue par le client
- [x] Comptes LEONX centralisés (service `leonx-comptes`, sans mot de passe, tickets signés, PC liés par code, clé de secours)
- [x] Comptes LEONX dans le launcher (créer, lier par code, gérer ses PC, secours ; serveurs à compte obligatoire)
- [x] Nom du compte comme pseudo en jeu (réservé contre l'usurpation, joueurs avec compte marqués ✓)
- [x] Police complète du launcher (polices du système en secours, écritures d'Asie chargées à la demande)
- [x] Polices de secours dans la fenêtre du client (module partagé avec le launcher)
- [x] Chat dans la fenêtre du client (T pour écrire, messages qui s'effacent, historique)
- [x] Défilement du chat (100 messages, molette, Page préc. / suiv., collé en bas) et avis « vous écrivez trop vite »
- [x] Expulsion pour flood : refus oubliés avec le temps, avertissement avant expulsion
- [x] Filtre des messages répétés (spam lent : même message au plus 2 fois par minute)
- [x] Audit des dépendances (`cargo deny`) et intégration continue GitHub (tests à chaque push, failles chaque nuit)
- [x] Entités et véhicules, propriété réseau, state bags
- [x] Streaming d'assets (dossier `stream/`, téléchargement vérifié avec reprise, cache)
- [x] PNJ : tâches répliquées, simulation par le joueur proche ou le serveur, santé et mort
- [x] Combat et armes vérifiés par le serveur (dégâts, cadence, munitions, portée)
- [x] Dégâts des véhicules (tirs, chocs, moteur, explosions) décidés par le serveur
- [x] Interface (NUI) sans navigateur : panneaux Rust, focus, isolation, limites
- [x] Chat vocal relayé par le serveur (proximité, radio, appels)
- [x] Capture micro et codec Opus (Rust pur), tampon de gigue, FEC, détection de voix
- [x] Voix 3D (panoramique, écran de la tête, voix de dos), effets radio et téléphone
- [x] Suppression d'écho et de bruit, gain automatique du micro
- [x] Occlusion de la voix par les murs (géométrie décrite par les resources, habitacles de véhicules)
- [x] Portes et diffraction (la voix contourne le bord d'une porte et semble en venir)
- [x] Chemins par plusieurs portes (pièce, couloir, autre pièce : jusqu'à 3 portes)
- [x] Propagation par les couloirs (voix guidée, angles des couloirs en L)
- [x] Croisements de couloirs (T, X, bout à bout : trouvés tout seuls, la voix s'y partage)
- [x] Escaliers entre étages (la cage perce les dalles, la voix passe par la volée)
- [x] Cages d'escalier sur plusieurs étages (puits qui perce toutes les dalles, perte par étage passé)
- [x] Réverbération des cages d'escalier (acoustique tirée de la forme du puits, traîne entendue depuis les paliers)
- [x] Échos des volées et paliers (paliers et demi-paliers partiels, son qui passe par le jour, flottement entre paliers)
- [x] Échos de l'escalier simple (contremarches en « gazouillis », pente et paillasse)
- [x] Réverbération de l'escalier simple (volée ouverte hors des pièces, ou cage fermée, et ses deux parois)
- [x] Escalier simple dans une cage d'escalier (ses paliers remplacent les demi-paliers supposés)
- [x] Réverbération des pièces (acoustiques décrites par les resources)
- [x] Premières réflexions (sources images, échos des six faces de la pièce)
- [x] Réflexions du second ordre (coins, arêtes, allers-retours : jusqu'à 24 échos)
- [ ] Occlusion et pièces tirées des collisions du jeu lui-même (demande le client GTA VI)
- [x] Rendu graphique de l'interface (egui ; fenêtre `--fenetre` du client de test)
- [ ] Surcouche de l'interface dans l'image du jeu (demande le client GTA VI)
- [ ] Client dans le jeu, quand une version PC de GTA VI existera

## Licence

MIT

[wasmtime]: https://wasmtime.dev
[quinn]: https://github.com/quinn-rs/quinn
[egui]: https://github.com/emilk/egui
