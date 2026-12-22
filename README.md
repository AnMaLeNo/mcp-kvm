# mcp-kvm

Serveur MCP qui permet à un agent (Claude Code, par exemple) d'utiliser un ordinateur physique comme le ferait une personne assise devant : il voit l'écran par la sortie HDMI et agit par un clavier et une souris USB. Rien n'est installé sur l'ordinateur piloté, la « cible » : cela marche donc aussi dans un BIOS, un menu de démarrage ou un installateur.

```
                        HDMI ──► adaptateur HDMI vers USB ──► machine de contrôle
  cible                                                        (serveur MCP)
        ◄── USB ── carte cible ◄── 1 fil + masse ── carte pont ◄── USB ──┘
          (clavier + souris)                      (port série)
```

- **Écran** : un adaptateur HDMI vers USB, vu comme une webcam par la machine de contrôle.
- **Entrées** : deux cartes RP2040-Zero reliées par un fil de signal et la masse. La carte cible se présente à la cible comme un clavier, une souris relative (toutes deux au protocole de démarrage, celui que lisent les BIOS) et un pointeur absolu. La carte pont se présente à la machine de contrôle comme un port série. Les alimentations des deux machines ne sont pas reliées.

Tout est écrit en Rust, du serveur aux firmwares des cartes.

## Matériel

| Pièce | Essayée |
|---|---|
| Adaptateur HDMI vers USB | MacroSilicon MS2109 (« USB3. 0 capture »), 1920×1080 en images compressées |
| Deux cartes RP2040 | Waveshare RP2040-Zero (2 Mo de mémoire flash) |

| Carte pont (machine de contrôle) | Carte cible (cible) |
|---|---|
| GND | GND |
| GP13 | GP2 |

La ligne est au repos à 1 par les tirages internes des puces, et une carte ne fait que la tirer à 0 : deux cartes qui parleraient ensemble ne peuvent pas se mettre en court-circuit.

**Avec une seule carte** : le firmware `target-serial` ajoute un port série à la carte cible, et le serveur la joint par la cible elle-même, en SSH (`KVM_LINK=ssh:utilisateur@cible`, avec `mcp-kvm` installé là-bas). Il n'y a pas de câblage, mais il faut un système démarré : ni BIOS ni menu de démarrage.

## Installer

### Sur Linux, en service

Un seul programme tient l'adaptateur et la carte, et toutes les sessions de la machine s'y connectent : deux programmes se disputeraient le matériel. Il fait une action à la fois.

Il faut Rust 1.93 ou plus récent, et un compte des groupes `video` (l'adaptateur) et `dialout` (la carte).

```sh
git clone https://github.com/AnMaLeNo/mcp-kvm.git ~/prod/mcp-kvm/repo && cd ~/prod/mcp-kvm/repo
sudo cp deploy/99-mcp-kvm-capture.rules /etc/udev/rules.d/
sudo udevadm control --reload && sudo udevadm trigger --settle --action=bind --subsystem-match=usb
cargo build --release --locked -p mcp-kvm
target/release/mcp-kvm install         # écrit ../data/env et l'unité systemd, puis lance le service
claude mcp add --scope user --transport http kvm http://127.0.0.1:8930/mcp
```

La règle udev est indispensable. Sans elle, Linux met l'adaptateur en veille USB deux secondes après la dernière capture, et un adaptateur en veille ne se présente plus comme un écran : la cible le voit débranché, n'affiche rien au démarrage, et les captures sont noires.

- État et journal : `systemctl --user status mcp-kvm`, `journalctl --user -u mcp-kvm`.
- Mise à jour : `target/release/mcp-kvm update` récupère la dernière version, la compile et relance le service.
- Un changement de `data/env` demande `systemctl --user restart mcp-kvm`. Débrancher puis rebrancher la carte ou l'adaptateur n'en demande pas.
- Le serveur ne demande aucune identification : il refuse d'écouter ailleurs que sur `127.0.0.1`, et ne répond pas aux pages web.

### Sur macOS, ou sans service

```sh
cargo build --release --locked -p mcp-kvm
claude mcp add kvm -- "$PWD/target/release/mcp-kvm" stdio
```

Le serveur vit alors avec la session qui l'a lancé. S'il trouve un service sur la machine, il passe par lui. Sur macOS (14 ou plus récent), l'application qui le lance doit avoir le droit de lire la caméra.

## Les cartes

```sh
cargo xtask firmware                    # écrit bridge.uf2, target.uf2 et target-serial.uf2 dans target/firmware/
```

Cela demande [rustup](https://rustup.rs), qui installe de lui-même le compilateur pour ces puces.

**La première fois**, brancher la carte sur un ordinateur en tenant son bouton BOOT, et copier son fichier `.uf2` sur le disque `RPI-RP2` qui apparaît.

**Ensuite**, plus besoin d'y toucher : le nouveau firmware passe par le même chemin que les commandes, fil compris, sans rien demander à la cible (`mcp-kvm` désigne ici `target/release/mcp-kvm`).

```sh
mcp-kvm flash target target/firmware/target.uf2
mcp-kvm flash bridge target/firmware/bridge.uf2
```

La carte vérifie ce qu'elle a reçu, redémarre, et son chargeur échange les deux versions. La nouvelle est à l'essai jusqu'à ce que le serveur, l'ayant entendue répondre, la garde. Si elle ne démarre pas, se fige, ou si personne n'arrive à lui parler en une minute, l'ancienne revient d'elle-même. Une coupure de courant pendant l'échange ne casse rien : il reprend au démarrage suivant.

`flash` et `raw` visent les cartes de cette machine ; `--machine` en désigne une autre.

Le serveur parle aussi aux cartes d'avant la version 1.0 ; il faut seulement les flasher à la main une dernière fois pour passer à celle-ci.

## Les outils de l'agent

| Outil | Rôle |
|---|---|
| `screenshot` | L'écran. Avec `wait_seconds`, attend qu'il change : un démarrage, une installation |
| `zoom` | Une région à la résolution de la capture, agrandie si elle est petite |
| `click`, `move`, `drag`, `scroll` | La souris, en pixels de la capture |
| `type_text` | Du texte, dans la disposition de clavier de la cible |
| `key` | Une touche ou une combinaison, tenue (`hold_seconds`) ou répétée. Avec `interval_seconds`, la tapote pendant que la cible redémarre, pour entrer dans un BIOS |
| `status` | État du matériel, disposition du clavier, souris acceptée, machines qui portent un KVM |
| `set_keyboard_layout` | Change la disposition et le système visés, sans redémarrer le serveur |
| `recalibrate_pointer` | Cherche de nouveau quelle souris la cible accepte |

Une action renvoie l'écran une fois qu'il s'est stabilisé. Commencée, elle va jusqu'au bout même si l'agent s'en va : coupée au milieu, elle laisserait une touche enfoncée. Une attente, elle, s'arrête, pour laisser la place aux autres.

**Une seule façon de cliquer, deux souris.** Un système accepte le pointeur absolu, un BIOS seulement la souris relative. Le serveur trouve laquelle en regardant l'écran : il déplace le curseur de quelques pixels et le remet ; ce qui a changé puis est revenu, c'est le curseur. S'il est là où on l'attend, le pointeur absolu marche. Sinon, il pousse la souris relative dans le coin, avance de distances connues, en tire le nombre de pixels par unité, et corrige l'écart qui reste avant de cliquer. S'il n'arrive pas à moins de 2 pixels du point, l'outil refuse. Le choix est refait quand la cible redémarre.

**Un écran tout noir** est pris pour un affichage en veille : le serveur appuie sur Maj et regarde l'écran quelques secondes. S'il reste noir, il le dit.

## Réglages

Par variables d'environnement (dans `data/env` pour le service) ou par options de la commande.

| Variable | Rôle | Défaut |
|---|---|---|
| `KVM_LAYOUT` | disposition du clavier de la cible au départ : `us` (QWERTY) ou `fr` (AZERTY) | `us` |
| `KVM_TARGET_OS` | système de la cible au départ : `windows`, `linux`, `macos` ou `other` (BIOS, menu de démarrage, installateur) | `windows` |
| `KVM_PEERS` | autres machines qui portent un KVM, par leur nom pour `ssh`, séparées par des virgules | aucune |
| `KVM_NAME` | nom de cette machine pour les agents, quand il y en a plusieurs | son nom d'hôte |
| `KVM_LISTEN` | adresse du service, sur cette machine seulement | `127.0.0.1:8930` |
| `KVM_LINK` | chemin vers la carte : `serial`, `serial:<port>`, `ssh:<utilisateur@cible>`, ou `program:<commande>` pour un programme qui parle comme `mcp-kvm relay` | `serial` (le port d'une carte branchée) |
| `KVM_CAPTURE_DEVICE` | nom de l'adaptateur, ou sur Linux son chemin `/dev/video*` | `USB3. 0 capture` |
| `KVM_CAPTURE_SIZE` | taille d'image demandée à l'adaptateur | `1920x1080` |
| `KVM_SCREENSHOT_WIDTH` | largeur des captures données à l'agent | `1280` |
| `KVM_POINTER` | souris : `auto`, `absolute` ou `relative` | `auto` |

Le clavier envoie des positions de touches : la disposition doit être celle réglée sur la cible, sinon « notepad » tapé en `us` sur une cible française donne « notepqd ». Le système compte aussi : Windows reçoit par codes Alt les caractères que la disposition n'a pas, l'AZERTY d'un Mac n'est pas celui d'un PC, et les touches mortes ne se comportent pas partout pareil. Un BIOS et GRUB lisent en général les touches en `us`.

## Plusieurs machines

Chaque machine qui porte un KVM a son service. Reliés, ils se prêtent leur KVM : une session a les mêmes outils où qu'elle tourne.

Il suffit d'un accès SSH dans un sens. Sur la machine qui l'a, écrire dans `data/env` le nom de l'autre pour `ssh`, et relancer :

```sh
KVM_PEERS=pi
```

L'autre n'a rien à régler, et la liaison sert dans les deux sens. Elle passe par SSH ; rien n'écoute sur le réseau. Coupée, elle se refait toute seule.

- Chaque outil prend un argument `machine`. Sans lui, l'appel va à la seule machine dont le matériel est branché ; s'il y en a plusieurs, l'outil refuse et les nomme.
- `machine` désigne la machine qui porte le KVM, pas l'ordinateur piloté : le serveur ne sait pas où vont les câbles, seul l'écran le montre.
- Une machine porte son nom d'hôte, ou celui que donne `KVM_NAME`. Deux machines du même nom ne servent ni l'une ni l'autre : on ne saurait pas chez laquelle irait une frappe.
- La machine se choisit à chaque appel et n'est jamais retenue : le service est partagé entre des sessions qu'il ne distingue pas, et un choix retenu enverrait les frappes de l'une à l'ordinateur choisi par l'autre.
- Un appel dont la liaison casse en route n'est pas refait : il a pu être exécuté. L'erreur le dit.

## À la main

Les commandes passent par le service de la machine s'il tourne, et se servent elles-mêmes du matériel sinon.

```sh
mcp-kvm screenshot ecran.jpg
mcp-kvm click 640 360 --shot apres.jpg
mcp-kvm type 'bonjour' --machine pi
mcp-kvm status
mcp-kvm raw info             # une ligne du protocole des cartes
mcp-kvm --help
```

## Choisir le système de démarrage à distance

[boot-selector/](boot-selector/) est un mini-système qui démarre en premier, lit sur un broker MQTT le système voulu et y redémarre. Il est indépendant du serveur ; il complète le KVM pour une machine à plusieurs systèmes.

## Limites connues

Du matériel et des cibles :

- Avant le démarrage du système, une carte graphique choisit seule sur quelle sortie elle affiche. Sur le PC essayé, avec l'écran en DisplayPort et l'adaptateur en HDMI, le BIOS n'apparaissait que sur l'écran ; avec les deux en HDMI, il apparaît sur la capture.
- Un répartiteur HDMI a cessé de transmettre l'image après un redémarrage de la cible, jusqu'à être retiré : ne pas compter dessus sans personne à côté.
- Sous Windows, une nouvelle combinaison d'écrans démarre en mode « étendu » : la capture montre un second bureau vide et le pointeur ne tombe pas où il faut. Passer en mode « dupliquer » (`Win+P`).
- GRUB prend les frappes lentement (3 à 7 par seconde) et redessine son écran avec plusieurs secondes de retard. Arrêter son compte à rebours par une touche, sans attendre de le voir.
- La molette n'existe pas avec la souris relative : utiliser les flèches et Page précédente/suivante. Là où le système accélère cette souris (un BIOS ne le fait pas), un clic tombe juste mais un glisser peut s'arrêter à côté ; l'outil le dit.
- Une carte dont la puce RP2040 est une des toutes premières (révisions B0 et B1) peut ne pas être reconnue derrière un hub USB chargé : le firmware ne contourne pas ce défaut (RP2040-E5).

Du projet :

- Deux dispositions de clavier : `us` et `fr`. Sur un Mac français, `<` et `>` supposent que macOS a pris la carte pour un clavier américain, ce qu'il demande au premier branchement.
- Identifiants USB de test (`1209:0001` à `1209:0003`) : à remplacer avant toute diffusion.

## Développer

```
crates/protocol   ce que les cartes et le serveur se disent, et la logique des cartes (sans système)
crates/mcp-kvm    le programme : service, commandes, capture, clavier, souris, liaison entre machines
crates/bench      un banc d'essai sans matériel : fausses cartes derrière un vrai port série, faux ordinateur
firmware/         les programmes des deux cartes et leur chargeur
boot-selector/    le sélecteur de démarrage
xtask/            ce que cargo ne fabrique pas seul : `cargo xtask firmware`, `cargo xtask selector`
```

`cargo test --workspace` suffit : les fausses cartes exécutent la logique des vrais firmwares, et le faux ordinateur a un curseur qui suit la souris comme le font un système, un BIOS ou une souris accélérée. Le fil peut y être bruité, la cible éteinte, la carte débranchée. Pour essayer sur un vrai système sans matériel, `cargo run -p kvm-bench --example vm` prend une machine virtuelle QEMU pour cible. Le protocole est décrit dans [docs/protocol.md](docs/protocol.md).

### État des essais

| Partie | Vérifiée comment |
|---|---|
| Serveur et service | en production sur un PC et un Raspberry Pi, avec un Mac pour cible (image, touche, pointeur) ; sur le banc d'essai, et aux commandes de l'installateur français de Windows 11 dans une machine virtuelle : les deux souris, la molette, le glisser, une console en AZERTY |
| Liaison entre machines | en production, par SSH, entre un PC et un Raspberry Pi ; et sur le banc d'essai |
| Tables de clavier | comparées caractère par caractère à Unicode CLDR (Windows, Mac) et à libxkbcommon (Linux) |
| Firmwares et leur mise à jour | sur les vraies cartes : frappe comparée octet par octet, souris, relâchement automatique, mise à jour par le fil, retour de l'ancienne version ; et dans un émulateur de RP2040 pour le reste (coupures de courant, parasites, mélange avec les anciens firmwares) |
| Sélecteur de démarrage | dans une machine virtuelle avec Secure Boot, en filaire et en Wi-Fi |
| Capture sur macOS | compilée, pas encore essayée sur un Mac |

La version d'avant (Python et C), dont celle-ci reprend le protocole et la façon de trouver le curseur, a piloté Windows 10 et 11, Ubuntu, Debian, GRUB et un BIOS MSI.

### Ce qui n'est pas en Rust

- Les deux courts programmes du périphérique PIO qui fait parler le fil : ils sont écrits dans l'assembleur propre à cette puce, seule langue qu'elle comprenne, à l'intérieur du code Rust ([firmware/board/src/wire.rs](firmware/board/src/wire.rs)).
- Dans l'image du sélecteur : le noyau Linux, GRUB et shim (signés, pour que Secure Boot reste actif) et `wpa_supplicant`, repris du système installé.
- Les fichiers que lisent d'autres programmes : unité systemd, règle udev, configuration de GRUB, plan mémoire de l'éditeur de liens.
