# Stabilité : les crashs de FiveM et comment LEONX les évite

Ce document recense les causes de crash et de gel les plus courantes sur FiveM, et la
protection correspondante dans LEONX. Les causes viennent de la documentation de Cfx.re,
de leur forum et de guides d'hébergeurs (sources en fin de page). Les protections notées
**fait** sont dans le code et testées ; les autres sont prévues avec la fonctionnalité concernée.

## Côté serveur

| Cause sur FiveM | Effet | Protection LEONX | État |
|---|---|---|---|
| Script avec une boucle lourde ou infinie | « server thread hitch warning », serveur figé | Délai maximal par appel (watchdog par interruption d'époque wasmtime, `script_timeout_ms`) : le script est coupé et mis en défaut, le serveur continue | fait |
| Script lent mais pas infini | Hitch, tous les joueurs saccadent | Mesure du temps de chaque appel de script, alerte au-delà d'un seuil et rapport `perf` par resource (équivalent du profiler) | fait |
| Script qui fuit la mémoire | RAM qui grimpe pendant des heures puis crash ou OOM | Plafond de mémoire par resource : au-delà, l'allocation échoue et la resource est mise en défaut, sans toucher aux autres | fait |
| Erreur dans un script | Resource cassée, parfois effets en cascade | Chaque resource est isolée (WASM) ; une erreur la met en défaut, `restart` la relance | fait |
| Requête de base de données synchrone et lente | Hitch | Requêtes SQLite locales avec un délai maximal : une requête trop longue est interrompue au lieu de geler le tick | fait |
| Événements qui se renvoient à l'infini | Gel | Limite de cascade (1024 événements par déclenchement) | fait |
| Client qui inonde le serveur d'événements (`TriggerServerEvent` dans une boucle) | « network event overflow », gel ou crash du serveur | Limiteur de débit par joueur (messages par seconde) : au-delà, les messages sont ignorés, puis le joueur est expulsé | fait |
| Données énormes envoyées par un client | Mémoire, gel | Taille maximale par message (trame et payload d'événement) | fait |
| Données énormes ou trop fréquentes envoyées aux clients | Saturation, joueurs en timeout | File d'envoi bornée par joueur : un joueur qui ne suit pas est déconnecté proprement au lieu de faire gonfler la mémoire du serveur | fait |
| Événement réseau appelable par n'importe qui (failles d'argent, etc.) | Triche, états incohérents | Seuls les événements déclarés avec `on_net` sont acceptés depuis le réseau | fait |
| Données de position falsifiées (NaN, téléportation) | Calculs faussés, crash de scripts | Rejet des valeurs non finies, vitesse maximale vérifiée par le serveur | fait |
| Connexions en masse / handshake jamais terminé | Épuisement des slots et des sockets | Délai de handshake, limite de connexions par IP, adresse vérifiée par jeton avant toute connexion (« retry » QUIC) : pas de connexions depuis des IP usurpées | fait |
| Paquets perdus (Wi-Fi, 4G) qui figent tout le monde | Saccades, « timeout » | QUIC sur UDP : positions et snapshots en datagrammes, un paquet perdu est remplacé au tick suivant sans bloquer le reste ; snapshots découpés pour tenir dans un paquet | fait |
| Écoute ou modification du trafic (Wi-Fi public, box piratée) | Vol du mot de passe, triche, faux serveur | Chiffrement TLS 1.3 ; empreinte du serveur retenue par le client ; signature du joueur liée à la session | fait |
| Amplification UDP (le serveur utilisé pour inonder une victime) | Serveur complice d'une attaque | Retry QUIC : rien de volumineux n'est envoyé à une adresse non vérifiée | fait |
| Usurpation d'identité (pseudo ou identifiant d'un autre joueur) | Vol de personnage, de droits admin | Identifiant dérivé d'une clé Ed25519, prouvé par signature d'un défi aléatoire à chaque connexion ; données liées à l'identifiant, pas au pseudo | fait |
| Commande d'administration lancée par un joueur | Triche, sanctions abusives | Commandes réservées vérifiées par le serveur avant l'appel du script (permission `command.<nom>`) | fait |
| Panique du code Rust du serveur (bug) | Crash complet | Les natives ne paniquent pas sur une entrée de script (arguments validés) ; le verrou de l'état ne peut pas être « empoisonné » | fait |
| Spam d'entités (objets, véhicules) par des tricheurs | Limites d'entités atteintes, crash | Seul le serveur crée des entités (un client ne peut rien faire apparaître) ; quotas global et par resource (`max_entities`, `max_per_resource`) ; entités supprimées à l'arrêt de leur resource | fait |
| Modèles invalides ou modifiés (ex. un véhicule déguisé en hélicoptère) | Crash des autres joueurs | Noms de modèles validés et liste blanche optionnelle (`[entities] models`) ; type d'entité fixé par le serveur à la création | fait |
| Client qui déplace l'entité d'un autre ou la « téléporte » | Véhicules volés, désynchronisation | Seul le joueur propriétaire (conducteur ou le plus proche) envoie la position ; vitesse vérifiée, sinon le véhicule est replacé | fait |
| State bags remplis par un client | Mémoire, désynchronisation | State bags écrits par le serveur seulement ; clés, valeurs et nombre de clés bornés | fait |
| PNJ « volés » par un tricheur qui en est propriétaire (téléportés, emmenés) | PNJ utilisés pour tricher, désynchronisation | Positions comparées à la tâche du PNJ (zone, destination, joueur suivi), refusées sinon ; un PNJ mort ne bouge plus ; santé et mort décidées par le serveur | fait |
| Trop de PNJ | Saccades, crash du client | Quota `max_peds` ; positions de toutes les entités en un message par tick (pas d'expulsion pour flood) | fait |
| PNJ sans propriétaire (personne à côté) | PNJ figés, ou supprimés par le jeu | Simulation par le serveur jusqu'au retour d'un joueur | fait |
| Dégâts annoncés par le client (« one-shot », « god mode » des autres, dégâts modifiés) | Joueurs tués d'un coup, triche massive | Le client dit seulement « j'ai tiré sur X » ; le serveur calcule les dégâts (arme, tête, armure) et tient la santé ; événement `weaponDamage` annulable par les scripts | fait |
| Armes données par un *mod menu* (« give weapon ») | Armes interdites en jeu | Une arme n'existe que si un script serveur l'a donnée : tir ou sélection d'une autre arme refusé | fait |
| Cadence de tir et munitions modifiées (« rapid fire », munitions infinies) | Mitraillage impossible | Cadence, chargeur, réserve et rechargement comptés par le serveur (25 % de marge pour la latence) | fait |
| Tirs à travers la carte, « magic bullet » | Joueurs tués hors de vue | Portée de l'arme et point d'impact comparés à la position que le serveur connaît de la cible | fait (sans ligne de vue) |
| Rafales de tirs impossibles, « aimbot » | Triche | Expulsion au-delà de `max_invalid_shots` tirs refusés par minute ; part de tirs à la tête anormale signalée ; journal limité pour ne pas être noyé | rafales : fait ; aimbot : alerte seulement |
| Explosions créées par un client (spam d'explosions) | Morts en masse, crash des clients | Aucun message réseau ne permet à un client de créer une explosion : seul le serveur en crée (véhicule détruit, script) ; explosions en chaîne bornées (32) | fait |
| Joueur mort qui continue d'agir | Désynchronisation, triche | Mort décidée par le serveur : positions, tirs et entrée en véhicule ignorés jusqu'à la réapparition | fait |
| Véhicules abîmés ou réparés par le client (« godmode » de véhicule, réparation instantanée) | Triche, véhicules indestructibles | Carrosserie et moteur tenus par le serveur ; les chocs sont déduits par le serveur des positions (perte de vitesse brutale), les tirs vérifiés comme sur les joueurs ; seul un script répare | fait |
| Véhicule au moteur détruit qui roule quand même | Triche | Vitesse bornée par le serveur (`dead_engine_speed`) ; une épave ne bouge plus et personne n'y monte | fait |
| Marge de vitesse ajoutée à chaque message | Un client qui envoie 20 positions par seconde gagne 20 fois la marge | Budget de distance par entité : la vitesse moyenne reste bornée, seule une courte rafale est tolérée | fait |
| Positions acceptées sans contrôle juste après une correction ou une téléportation | Téléportation libre pendant la « période de grâce » | Pendant une correction, les positions impossibles sont ignorées, jamais acceptées (joueurs et entités) | fait |
| Écoute de n'importe quel canal vocal (client Mumble modifié qui rejoint la radio de la police ou un canal à l'autre bout de la carte) | Espionnage, triche | Le serveur choisit seul les auditeurs de chaque trame : proximité calculée sur ses positions, canaux radio et appels attribués par les scripts serveur ; le client dit seulement sur quel canal il parle | fait |
| Canal radio que le joueur s'attribue lui-même | Accès aux canaux réservés | Aucun message réseau ne permet de choisir un canal : seule une native serveur le fait, après les vérifications du script (`leonx.radio.services` dans `leonx-voix`) | fait |
| Flood de trames vocales | Saturation du serveur et des auditeurs | Limite à part pour la voix (60 trames/s, rafale 100), trames de 512 octets au plus ; excédent jeté, puis expulsion ; file de réception bornée | fait |
| Serveur vocal séparé qui plante ou se désynchronise (« plus de voix jusqu'à la reconnexion ») | Voix coupée | Pas de serveur vocal à part : la voix passe par la connexion de jeu (QUIC, datagrammes), et l'état vocal est renvoyé au client à chaque changement | fait |

## Côté client

| Cause sur FiveM | Effet | Protection LEONX | État |
|---|---|---|---|
| Script client qui boucle | Jeu figé | Même watchdog que le serveur (200 ms par appel) | fait |
| Script client qui fuit la mémoire | Crash après un long moment de jeu | Plafond de mémoire par script client | fait |
| Script client malveillant | Vol de données, actions sur le PC | Isolation WASM : aucun accès aux fichiers ni au réseau, seulement les natives client | fait |
| Cache corrompu (« vide ton cache ») | Crash au chargement | Cache adressé par empreinte SHA-256, vérifiée à chaque lecture : un fichier abîmé est retéléchargé | fait |
| Téléchargement gelant le jeu | Saccade ou gel au chargement | Téléchargement et compilation dans un thread à part, la boucle de jeu continue | fait |
| Version client/serveur différente | Comportements imprévisibles | Version du protocole vérifiée à la connexion | fait |
| Assets streamés trop nombreux ou trop gros (« Pool Full », textures énormes) | Crash du jeu | Tailles maximales (fichier, resource, serveur) et nombre de fichiers vérifiés par le serveur avant publication : la resource ne démarre pas | fait |
| Deux resources qui streament le même fichier | Un modèle en écrase un autre, bugs incompréhensibles | Noms en double refusés (casse et dossiers ignorés) : la seconde resource ne démarre pas, avec un message qui nomme la première | fait |
| Téléchargement coupé ou corrompu | Reconnexion qui retélécharge tout, fichier abîmé chargé par le jeu | Reprise (`Range`) ; empreinte SHA-256 vérifiée avant d'entrer dans le cache et à chaque lecture | fait |
| Cache qui grossit sans fin | Disque plein | Cache plafonné, nettoyé en commençant par les fichiers les moins récemment utilisés | fait |
| Fichier publié par erreur (lien vers un fichier du serveur, `.exe`) | Fuite de secrets, fichiers dangereux chez les joueurs | Liens symboliques refusés, extensions autorisées seulement | fait |
| Interface web (NUI/CEF) qui fuit | Crash « out of memory » | Pas de navigateur : panneaux décrits en Rust et dessinés par le client ; 16 panneaux par resource, 400 éléments et 64 Ko par panneau, 30 mises à jour par seconde | fait |
| Souris bloquée à l'écran (`SetNuiFocus` jamais rendu) | Joueur coincé, obligé de quitter | Un seul panneau a le focus ; Échap le ferme toujours, quoi que fasse le script | fait |
| Injection HTML/JavaScript dans la NUI (pseudo ou message piégé) | Code exécuté chez tous les joueurs, vol de données | Ni HTML ni JavaScript : un texte est affiché tel quel ; images limitées aux png/jpg streamés | fait |
| Resource plantée ou arrêtée qui laisse son interface ouverte | Menu figé, focus perdu | Panneaux d'une resource arrêtée ou en défaut fermés dans la seconde ; une resource ne touche qu'à ses panneaux et ne reçoit que leurs événements | fait |
| Paquet audio malformé envoyé par un autre joueur | Crash du décodeur, donc du jeu, chez tous ceux qui l'entendent | Décodeur Opus en Rust pur ; erreur ou panique rattrapée, décodeur réinitialisé, trame perdue ; échantillons invalides (NaN) ou démesurés remplacés ; testé avec 3000 paquets aléatoires | fait |
| Voix qui prend du retard au fil de la partie (horloges qui dérivent, rafales réseau) | Décalage croissant entre la voix et le jeu | Tampon de gigue borné à 300 ms par orateur : au-delà, les plus vieilles trames sont jetées ; micro limité à 1 s de son en attente | fait |
| Voix hachée dès qu'un paquet se perd | Mots coupés | FEC Opus (la trame perdue est reconstruite depuis la suivante) et masquage du codec ; remise dans l'ordre des paquets | fait |
| Micro ouvert sans le vouloir | Conversations privées diffusées | Touche « parler » par défaut ; la détection de voix est un choix du joueur ou du script | fait |
| Plusieurs joueurs qui crient en même temps | Son saturé, douloureux au casque | Écrêtage doux du mixage ; volume par joueur réglable par chacun (`/sourdine`) | fait |
| Voix 3D qui « saute » ou grésille quand le joueur tourne la tête | Clics dans le casque | Volumes et filtres qui glissent sur toute la trame au lieu de changer d'un coup ; positions invalides ignorées | fait |
| Joueur sans casque dont le micro renvoie le son des haut-parleurs | Les autres s'entendent en écho ; la détection de voix reste ouverte en permanence | Suppression d'écho (AEC3 de WebRTC, en Rust pur), active par défaut ; le retard est trouvé seul. Testé de 20 à 150 ms et sur une plage de 16 dB de volume : écho atténué de plus de 20 dB. De bout en bout : écho entendu à −36 dBFS sans nettoyage, inaudible avec | fait |
| Bruit de fond (ventilateur, clavier) envoyé en continu, ou amplifié par le gain automatique | Voix noyée ; fatigue des autres joueurs | Suppression du bruit (−14 dB au niveau moyen, voix gardée) ; gain automatique qui part de 0 dB et ne monte que sur la parole | fait |
| Traitement du micro qui plante (bug, valeur absurde) | Plus de voix, voire crash du jeu | Entrées bornées (NaN, valeurs démesurées) ; panique rattrapée : traitement coupé, son brut, échec compté | fait |
| Joueur entendu à travers les murs comme s'ils n'existaient pas | Conversations « secrètes » entendues depuis la pièce voisine ; immersion cassée | Occlusion côté client : murs et volumes fermés décrits par les resources, habitacles de véhicules ; effet glissant (pas de clic) | fait |
| Carte avec des milliers de murs qui ralentit l'audio | Voix hachée | Grille de 16 m (seuls les murs proches de la ligne sont testés ; 10 000 requêtes parmi 5000 murs en moins de 0,5 s en debug) ; calcul refait seulement si quelqu'un bouge ou si les murs changent ; 20 000 murs au plus | fait |
| Voix entendue par une porte ouverte comme à travers le béton, ou venant du mauvais côté | Joueur caché derrière un mur, introuvable alors que la porte est à côté | Portes : ligne droite libre par une porte ouverte, sinon détour par son bord (diffraction : perte selon l'angle et la distance en plus), voix 3D placée à la porte ; au plus 8 portes essayées par voix, dans la grille des murs, 4000 portes au plus | fait |
| Croisements de couloirs oubliés ou comptés deux fois | Voix qui traverse un X sans rien perdre, ou perte appliquée à un croisement derrière l'orateur | Croisements trouvés à l'ajout de chaque couloir (T, X, bout à bout), fusionnés à moins de 50 cm, retirés avec leur couloir ; une perte « tout droit » seulement si le croisement est entre les deux bouts du morceau (testé : quadrillage de 625 croisements) | fait |
| Étages coupés ou mal reliés | Voix d'un étage à l'autre à travers la dalle, ou muette alors qu'un escalier les relie | Dalles = murs plats ; la cage de l'escalier les perce au-dessus de la volée ; chemin par les deux paliers (deux angles et le guide de la volée), un escalier au plus une fois par chemin ; recherche limitée à la zone entre les joueurs (testé : deux étages, aller et retour symétriques) | fait |
| Étage mal deviné dans une cage | Voix qui passe par le mauvais palier, ou cage ignorée | Étage déduit de l'altitude de l'oreille (sol + 1 m, 60 cm de marge), rien sous le plus bas ni au-dessus du toit ; même étage : la cage ne sert pas ; une cage au plus une fois par chemin (testé : quatre niveaux, aller et retour, porte puis cage) | fait |
| Cage qui ne résonne pas, ou qui résonne partout | Puits sec, ou traîne de la cage entendue à travers le béton | Puits = pièce (la plus petite l'emporte), acoustique tirée de sa forme (Sabine), retirée avec la cage ; hors du puits, traîne écoutée depuis le palier à la hauteur de l'oreille et étouffée comme une voix (testé : puits ouvert, puits fermé −15 dB) | fait |
| Échos de cage d'escalier faux | Écho du fond du puits à 10 m alors qu'un palier est à 1 m, ou écho d'un palier caché derrière un autre | Paliers (moitié du puits) et demi-paliers (un quart) comme plaques partielles ; seules celles au-dessous ou au-dessus des deux joueurs renvoient ; ce qui passe une plaque (aller et retour) est compté pour les suivantes ; échos coupés sous −40 dB ou au-delà de 150 ms (testé : retards et gains de chaque plaque, puits tourné) | fait |
| Échos d'escalier simple hors de propos | Gazouillis des marches à travers un mur, d'un escalier lointain ou vu de dessous | Seulement à moins de 8 m de la cage de l'escalier pour les deux joueurs, sans rien entre eux ; contremarches vues d'en face et au-dessus de la pente ; reflet de la pente seulement s'il tombe sur la volée ; deux escaliers au plus (testé : gazouillis, pente, paillasse, mur entre les joueurs) | fait |
| Paliers de cage faux avec des volées déclarées | Un demi-palier supposé sous une volée droite, ou des paliers oubliés après un retrait | Un escalier appartient à la cage qui contient le milieu de sa volée (entre ses étages, 30 cm de marge) ; plaques recalculées à l'ajout et au retrait d'un escalier ou d'une cage, seulement pour les cages concernées ; un étage sans volée déclarée garde le demi-palier supposé (testé : volée droite, deux volées, escalier hors du puits, retrait, cage posée après) | fait |
| Réverbération d'escalier simple hors de propos | Un escalier ouvert qui couvre la salle où il est, ou une traîne sans fin | Escalier ouvert : seulement hors de toute pièce, cage ou escalier fermé ; avec `acoustics` : pièce à part entière (la plus petite l'emporte) ; traîne tirée de la forme (Sabine), bornée de 0,3 à 6 s ; échos des parois seulement pour deux joueurs dans la volée (testé : volée seule, dans une salle, cage fermée, retrait, sans réverbération) | fait |
| Couloir qui amplifie la voix sans limite, ou fait saturer | Voix plus forte au loin qu'à côté ; grésillement | Gain du couloir plafonné à +6 dB (et repris par l'absorption des parois au-delà de quelques dizaines de mètres), écrêtage doux en sortie (testé : crête ≤ 1) | fait |
| Recherche de chemins par plusieurs portes qui explose (étage de bureaux, des dizaines de portes) | Charge processeur, audio haché | 12 portes proches au plus, chaînes de 3 portes au plus, abandon d'une chaîne dès qu'elle perd 6 dB de plus que le meilleur chemin, 4 chaînes recalculées exactement ; calcul seulement quand quelqu'un bouge (0,15 ms par recherche en release, étage de 20 bureaux) | fait |
| Murs laissés par une resource arrêtée ou plantée | Voix étouffée pour toujours au même endroit | Murs et occlusions imposées retirés avec la resource (même nettoyage que les panneaux d'interface) ; une resource ne retire que ses propres murs | fait |
| Réverbération qui s'emballe ou ne s'arrête jamais (larsen numérique) | Sifflement, son qui enfle jusqu'à saturer | Gains de boucle calculés depuis le RT60 (toujours < 1), RT60 borné à 8 s, entrées invalides remplacées ; testé 10 s de bruit fort ; traîne éteinte puis pièce libérée | fait |
| Échos qui claquent quand un joueur se déplace (retards qui sautent) | Clics, grésillement dans une pièce | Passage de l'ancien jeu d'échos au nouveau en fondu sur chaque trame (testé : retard qui saute de 8 à 27 ms à chaque trame, pas de saut audible) ; aigus amortis | fait |
| Trop d'échos à calculer (second ordre, plusieurs orateurs dans la même pièce) | Charge processeur qui grimpe, trames audio en retard | Au plus 24 échos par orateur, ceux sous −40 dB ou au-delà de 150 ms ignorés ; fondu seulement quand le jeu d'échos change ; ordre 1 au choix du joueur (`!effets ordre 1`, `voice::set_reflection_order(1)`) | fait |
| Dizaines de pièces qui résonnent en même temps | Processeur saturé, voix hachée | Au plus 4 pièces actives, libérées dès que leur traîne est éteinte ; pièce de chaque joueur recalculée seulement s'il bouge | fait |
| Effets audio de script (radio, filtres) qui saturent le processeur ou se cumulent | Saccades, son haché | Effets intégrés au moteur, un jeu de filtres par orateur, coût fixe et faible ; pas de valeurs dénormales dans les filtres (très lentes) | fait |

## Sources

- [Résoudre les « server thread hitch warning » (Freak Hosting)](https://help.freakhosting.com/games/fivem/fixing-server-thread-hitch-warnings-in-fivem)
- [FiveM thread hitch warning fix (FiveMX)](https://fivemx.com/blog/fivem-thread-hitch-warning-fix)
- [Utiliser le profiler (documentation FiveM)](https://docs.fivem.net/docs/scripting-manual/debugging/using-profiler/)
- [Reliable network event overflow (forum Cfx.re)](https://forum.cfx.re/t/reliable-network-event-overflow/4912901)
- [Triggering client events with large arguments (forum Cfx.re)](https://forum.cfx.re/t/triggering-client-events-with-large-arguments/5269960)
- [Triggering events, événements latents (documentation FiveM)](https://docs.fivem.net/docs/scripting-manual/working-with-events/triggering-events/)
- [Rate limit on unreliable network event can be used to crash FXServer (forum Cfx.re)](https://forum.cfx.re/t/rate-limit-on-unreliable-network-event-can-be-used-to-crash-fxserver/1954636)
- [Secure your events (documentation FiveM)](https://docs.fivem.net/docs/developers/server-security/)
- [Server crash exploit protection (Space-Node)](https://space-node.net/blog/fivem-server-crash-exploit-protection-2026)
- [Pool Full, Size == 400 (forum Cfx.re)](https://forum.cfx.re/t/pool-full-size-400/753637)
- [Streaming textures with AddReplaceTexture will crash a lot of players (forum Cfx.re)](https://forum.cfx.re/t/streaming-textures-with-addreplacetexture-will-crash-a-lot-of-players/4110044)
- [Memory leaks and high RAM usage (Space-Node)](https://space-node.net/blog/fivem-memory-leak-diagnosis-fix-2026)
- [Server memory leak (forum Cfx.re)](https://forum.cfx.re/t/server-memory-leak/666012)
