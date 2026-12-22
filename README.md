# mcp-kvm

Serveur MCP qui permet à un agent (Claude Code, par exemple) d'utiliser un ordinateur physique comme le ferait une personne assise devant : il voit l'écran par la sortie HDMI et agit par un clavier et un pointeur USB. Rien n'est installé sur la cible, donc cela ne dépend pas de son système.

```
                        HDMI ──► adaptateur HDMI vers USB ──► machine de contrôle
  cible                                                        (serveur MCP)
        ◄── USB ── carte cible ◄── 1 fil + masse ── carte pont ◄── USB ──┘
            (clavier + pointeur)                 (port série)
```

- **Écran** : un adaptateur HDMI vers USB (vu comme une webcam) branché sur la machine de contrôle.
- **Entrées** : deux cartes RP2040-Zero. La carte cible se présente à la cible comme un clavier, une souris relative (toutes deux au protocole de démarrage, celui que lisent les BIOS) et un pointeur absolu (coordonnées X/Y, boutons, molette). La carte pont se présente à la machine de contrôle comme un port série. Elles se parlent par un fil de signal et la masse.

Chaque machine voit un port USB natif de RP2040 ; les alimentations 5 V des deux machines ne sont pas reliées.

## État actuel

Vérifié sur un PC (carte mère MSI B550, Windows 11 et Ubuntu en double amorçage), piloté de bout en bout par la capture et les deux cartes :

| Situation | Clavier | Souris |
|---|---|---|
| Windows | frappe exacte (560 caractères, symboles et accents), environ 67 caractères/s | pointeur absolu : clic, double-clic, clic droit, glisser, molette, au pixel près |
| Ubuntu 24.04 (écran de connexion et session) | connexion par mot de passe avec symboles, commandes tapées dans un terminal, `sudo` compris | pointeur absolu choisi automatiquement, clics dans les menus au point demandé |
| BIOS (MSI Click BIOS 5) | navigation, entrée dans le BIOS par Suppr et menu de démarrage par F11 au démarrage, redémarrage par Ctrl+Alt+Suppr | souris relative choisie automatiquement : clic et double-clic au pixel près |
| GRUB 2.12 | menu et ligne de commande, ligne de 110 caractères exacte ; 3 à 7 caractères/s selon la résolution, rythme imposé par GRUB | GRUB n'a pas de souris |

| Autre élément | État |
|---|---|
| Capture d'écran depuis le Mac | 1920×1080, 30 images/s, retard mesuré 0,07 à 0,11 s |
| Liaison à un fil entre les deux cartes | 3000 allers-retours (473 ko) sans erreur, 2,2 ms par `ping` |
| Durée d'une action avec sa capture | environ 0,5 s sous Windows, 1,7 s pour un clic dans le BIOS |
| Flash des deux cartes sans y toucher | fonctionne (5 s pour la carte cible) |

Vérifié aussi sur un portable Unowhy Y13 de 2020 sous Windows 10 en français, piloté depuis une machine de contrôle sous Ubuntu : capture par ffmpeg, pointeur absolu (clic, double-clic, clic droit, glisser, molette) et frappe en disposition `fr`, exacte sur 151 caractères (les 95 caractères ASCII, les accents, `~` et `` ` `` qui sont des touches mortes sous Windows, des majuscules accentuées par codes Alt), à 55 caractères/s.

Pas encore essayé : macOS comme cible, d'autres BIOS, d'autres adaptateurs de capture, la disposition `fr` sur une cible Linux.

## Câblage

| Carte pont (sur la machine de contrôle) | Carte cible (sur la cible) |
|---|---|
| GND | GND |
| GP13 | GP2 |

Les broches se changent à la compilation (`KVM_WIRE_PIN`). Le protocole est décrit dans [docs/protocol.md](docs/protocol.md).

### Avec une seule carte

Le firmware `kvm_hid_cdc` ajoute un port série USB à la carte cible : les commandes passent alors par la cible elle-même, que le Mac joint en SSH (`KVM_LINK=ssh:utilisateur@cible`). Ce montage ne demande aucun câblage, mais il exige un système démarré et un serveur SSH sur la cible : il ne permet donc ni le BIOS ni GRUB.

Un second port USB soudé sur des broches GPIO (Pico-PIO-USB) ne remplace pas la seconde carte tel quel : il ne peut être qu'hôte. En mode périphérique, il lui faut une résistance de 1,5 kΩ entre 3V3 et D+.

## Installation (machine de contrôle, macOS)

```sh
python3.12 -m venv .venv
.venv/bin/pip install -e .
tools/build-capture.sh      # module de capture natif, demande Xcode
tools/build.sh              # firmwares, demande le pico-sdk et arm-none-eabi-gcc
```

Chemins par défaut du pico-sdk 2.1.1 et de la toolchain : `~/pico/pico-sdk` et `~/pico/toolchain/bin` (variables `PICO_SDK_PATH` et `PICO_TOOLCHAIN_BIN`).

Sans le module de capture natif, le serveur se rabat sur ffmpeg, limité sur macOS au mode non compressé de l'adaptateur : 5 images/s et 0,5 à 0,6 s de retard.

### Sur Linux (testé sur un Raspberry Pi 5)

```sh
python3 -m venv .venv
.venv/bin/pip install -e .
sudo cp tools/linux/99-mcp-kvm-capture.rules /etc/udev/rules.d/
sudo udevadm control --reload && sudo udevadm trigger --settle --action=bind --subsystem-match=usb
```

Il n'y a pas de module natif à compiler : la capture passe par ffmpeg et v4l2, dans le mode compressé de l'adaptateur (30 images/s). L'utilisateur doit appartenir aux groupes `video` et `dialout`.

La règle udev est indispensable. Sans elle, Linux met l'adaptateur en veille USB deux secondes après la dernière capture, et un adaptateur en veille ne se présente plus comme un écran : la cible le voit débranché, n'affiche rien au démarrage, et les captures sont noires.

## Flasher les cartes sans y toucher

```sh
.venv/bin/python tools/flash_bridge.py     # carte pont, branchée sur le Mac
echo 'KVM_SSH=utilisateur@cible' > .kvm.env
tools/flash.sh                             # carte cible (ajouter « cdc » pour le montage à une carte)
```

La carte cible reçoit son firmware par son port USB, donc par la cible : `tools/flash.sh` lui demande de passer dans son chargeur, puis copie le fichier en SSH sur le disque `RPI-RP2` qui apparaît sur la cible. Il faut pour cela, sur la cible Windows, un serveur OpenSSH et un dossier `%USERPROFILE%\mcp-kvm-dev` contenant un environnement Python `venv` avec `pyserial`.

La toute première fois, chaque carte doit être branchée en maintenant son bouton BOOT. Les protections qui évitent d'y retoucher ensuite sont décrites dans [docs/protocol.md](docs/protocol.md).

## Utilisation

Réglages, par variables d'environnement :

| Variable | Rôle | Défaut |
|---|---|---|
| `KVM_LINK` | liaison vers la carte : `serial`, `serial:<port>` ou `ssh:<utilisateur@cible>` | port série local s'il y en a un, sinon SSH vers `KVM_SSH` |
| `KVM_SSH` | `utilisateur@cible`, pour la liaison SSH | aucun |
| `KVM_CAPTURE_DEVICE` | nom de l'adaptateur de capture, ou sur Linux son chemin `/dev/video*` | `USB3. 0 capture` |
| `KVM_CAPTURE_SIZE` | taille d'image demandée à l'adaptateur | `1920x1080` |
| `KVM_CAPTURE_BACKEND` | `native`, `ffmpeg` ou `auto` | `auto` |
| `KVM_SCREENSHOT_WIDTH` | largeur des captures renvoyées à l'agent | `1280` |
| `KVM_LAYOUT` | disposition clavier réglée sur la cible : `us` (QWERTY) ou `fr` (AZERTY d'un PC) | `us` |
| `KVM_TARGET_OS` | système de la cible : `windows` (codes Alt pour les caractères absents de la disposition, touches mortes du français), `linux` ou `other` (BIOS, installateur, autre système) | `windows` |
| `KVM_POINTER` | souris utilisée : `auto`, `absolute` ou `relative` | `auto` |
| `KVM_LISTEN` | `hôte:port` où le serveur écoute en HTTP, pour plusieurs clients (voir « En service sur une machine Linux ») | vide : un seul client, par l'entrée et la sortie standard |
| `KVM_PEERS` | autres machines qui portent un KVM : `nom=http://127.0.0.1:8931/mcp`, séparées par des virgules (voir « Plusieurs machines de contrôle ») | aucune |
| `KVM_NAME` | nom de cette machine-ci, montré aux agents quand `KVM_PEERS` est réglé | son nom d'hôte |

Dans Claude Code :

```sh
claude mcp add kvm -- /chemin/vers/mcp-kvm/.venv/bin/mcp-kvm
```

Outils exposés : `screenshot`, `zoom`, `click`, `move`, `drag`, `scroll`, `type_text`, `key`, `status`, `set_keyboard_layout`, `recalibrate_pointer`. `status` dit aussi la disposition clavier et le système visé en cours, et ceux qu'on peut choisir ; `set_keyboard_layout` les change sans redémarrer le serveur, pour tous les agents qui s'en servent (`KVM_LAYOUT` et `KVM_TARGET_OS` ne donnent que les valeurs de départ). Les coordonnées sont celles de la capture renvoyée (origine en haut à gauche). Chaque action renvoie une nouvelle capture, prise une fois l'écran stabilisé.

Si `screenshot` trouve un écran entièrement noir, le serveur suppose que l'affichage de la cible s'est mis en veille : il appuie sur Maj, puis regarde l'écran une fois par seconde, quatre fois au plus. Dès qu'une image revient, il la renvoie en signalant qu'il a réveillé l'écran. Si l'écran est toujours noir à la cinquième capture, il répond qu'il n'y a pas d'image, sans en joindre.

Pour essayer à la main : `.venv/bin/python -m mcp_kvm.cli` (voir l'aide en tête de [src/mcp_kvm/cli.py](src/mcp_kvm/cli.py)).

### Une seule façon de cliquer, deux souris

L'agent demande toujours un point : `click(x, y)`. Le serveur choisit la souris que la cible accepte, en regardant l'écran :

1. Il place le pointeur absolu sur le point, le décale de 10 pixels et le remet. Ce qui a changé puis est revenu à l'image, c'est le curseur : s'il est là où on l'attend, le pointeur absolu fonctionne (cas de Windows).
2. Sinon il essaie la souris relative : il pousse le curseur dans le coin haut gauche, avance de distances connues et repère le curseur de la même façon. Il en tire le nombre de pixels par unité (sur le BIOS essayé : 1,25 en X et 0,94 en Y, soit 1024×768 étiré sur la capture).
3. En mode relatif, chaque déplacement repart du coin, puis le serveur repère le curseur et corrige l'écart restant. S'il n'arrive pas à moins de 2 pixels du point, l'outil refuse de cliquer.

Le choix est refait de lui-même quand la cible redémarre ou passe du BIOS à un système (la carte cible compte les configurations USB). L'outil `recalibrate_pointer` refait le test sur demande et rend compte du résultat. Chaque action de pointeur indique la souris utilisée, par exemple « Mouse used: absolute pointer » ou « Mouse used: relative mouse, 1.25 x 0.94 screenshot pixels per count ». Aucun modèle de reconnaissance n'est nécessaire, puisque c'est le serveur qui fait bouger le curseur.

### Taille du texte à l'écran

`KVM_SCREENSHOT_WIDTH` règle le nombre de pixels envoyés à l'agent, pas la taille du texte : une capture plus petite contient le même écran, en moins net. L'outil `zoom` renvoie une région à la résolution complète de la capture.

Pour que tout soit écrit plus gros, c'est la résolution de sortie de la cible qu'il faut baisser (ou sa mise à l'échelle qu'il faut augmenter), dans ses réglages d'affichage. L'adaptateur de capture ne peut pas l'imposer : c'est la cible qui choisit parmi les modes qu'il annonce.

## En service sur une machine Linux

Lancé par `claude mcp add kvm -- …/mcp-kvm`, le serveur vit avec la session qui l'a lancé. Deux sessions ne peuvent pas s'en servir ainsi sur la même machine de contrôle : l'adaptateur ne donne son image qu'à un processus à la fois, et deux processus qui écrivent à la carte pont mélangent leurs réponses. Quand plusieurs sessions partagent la cible, un seul serveur tient l'adaptateur et la carte, en service permanent, et les sessions s'y connectent en HTTP. Il ne fait qu'une action à la fois, et garde le choix de la souris d'une session à l'autre.

Installation, après les règles udev de « Sur Linux » :

```sh
mkdir -p ~/prod/mcp-kvm/data
git clone https://github.com/AnMaLeNo/mcp-kvm.git ~/prod/mcp-kvm/repo
cd ~/prod/mcp-kvm/repo
python3 -m venv .venv && .venv/bin/pip install -e .
cp deploy/env.exemple ~/prod/mcp-kvm/data/env      # puis régler KVM_LAYOUT, KVM_TARGET_OS…
cp deploy/mcp-kvm.service ~/.config/systemd/user/ && systemctl --user daemon-reload
systemctl --user enable --now mcp-kvm
claude mcp add --scope user --transport http kvm http://127.0.0.1:8930/mcp
```

- Le service tourne sous le compte de l'utilisateur : c'est ce compte qui doit pouvoir lire l'adaptateur (groupe `video`) et le port série de la carte pont (groupe `dialout`, pris en compte à la prochaine ouverture de session seulement).
- Le serveur ne demande aucune identification : `KVM_LISTEN` doit rester sur `127.0.0.1`. Il refuse les requêtes venues d'une page web (en-têtes `Origin` et `Host` étrangers).
- État et journal : `systemctl --user status mcp-kvm`, `journalctl --user -u mcp-kvm`.
- Mise à jour : `deploy/update.sh` (récupère, réinstalle, relance). En démarrant, le service relâche les touches et les boutons qu'un arrêt en pleine action aurait laissés enfoncés.
- Un changement de `data/env` demande `systemctl --user restart mcp-kvm`. Débrancher puis rebrancher la carte pont ou l'adaptateur n'en demande pas : le service les retrouve à l'action suivante.

## Plusieurs machines de contrôle

Chaque machine qui porte un KVM a son propre service. Déclarés l'un à l'autre, ces services se prêtent leur KVM : une session a les mêmes outils où qu'elle tourne, et le service auquel elle est connectée passe l'appel à celui de la bonne machine.

- Chaque outil prend un argument `machine` de plus : le nom de la machine dont on veut le KVM. Sans lui, l'appel va à la seule dont le matériel est branché ; s'il y en a plusieurs, l'outil refuse et les nomme. `status` les liste avec leur état, et chaque résultat commence par le nom de celle qui a servi.
- `machine` désigne la machine qui porte le KVM, pas l'ordinateur piloté : le serveur ne sait pas où vont les câbles, seul l'écran le montre.
- La machine se choisit à chaque appel et n'est jamais retenue : le service est partagé entre des sessions qu'il ne distingue pas, et un choix retenu enverrait les frappes de l'une à l'ordinateur choisi par l'autre.
- Un appel dont la liaison casse en route n'est pas renvoyé : il a pu être exécuté. L'erreur le dit.

Installation, avec le service déjà en place sur deux machines, ici `bureau` et `pi`, dont la première a un accès SSH à la seconde (`ssh pi`) :

```sh
# Sur bureau, puis sur pi, déclarer l'autre dans data/env et relancer
echo 'KVM_PEERS=pi=http://127.0.0.1:8931/mcp' >> ~/prod/mcp-kvm/data/env          # sur pi : bureau=http://…
systemctl --user restart mcp-kvm
# Sur bureau seulement : la liaison, qui sert dans les deux sens
cp ~/prod/mcp-kvm/repo/deploy/mcp-kvm-tunnel@.service ~/.config/systemd/user/ && systemctl --user daemon-reload
systemctl --user enable --now mcp-kvm-tunnel@pi
```

Le serveur ne demande aucune identification : les services se joignent par ce tunnel SSH et rien n'écoute sur le réseau. Pour une troisième machine, il faut un autre port ([deploy/tunnel.sh](deploy/tunnel.sh) le prend en second argument).

## Choisir le système de démarrage à distance

Le dossier [boot-selector/](boot-selector/) contient un mini-système qui démarre en premier, lit sur un broker MQTT le système voulu et y redémarre. Il est indépendant du serveur MCP ; il complète le KVM pour une machine à plusieurs systèmes.

## Limites connues

- Avant le démarrage du système, une carte graphique choisit seule sur quelle sortie elle affiche : aucun réglage ne permet de désigner l'adaptateur. Sur le PC essayé, avec l'écran en DisplayPort et l'adaptateur en HDMI, le BIOS n'apparaissait que sur l'écran ; avec les deux en HDMI sur la carte, il apparaît sur la capture. À vérifier sur chaque machine, en échangeant les câbles si besoin.
- Un répartiteur HDMI (une entrée, deux sorties) fait voir un seul écran à la cible, mais celui essayé a cessé de transmettre l'image après un redémarrage de la cible, sur ses deux sorties, jusqu'à être retiré. Ne pas compter dessus pour une machine redémarrée sans personne à côté.
- Sous Windows, une nouvelle combinaison d'écrans démarre en mode « étendu » : la capture montre alors un second bureau vide (image noire) et le pointeur absolu ne correspond plus à la capture. Passer en mode « dupliquer » (`Win+P`, ou `DisplaySwitch.exe /clone` dans la session). Le réglage est conservé aux redémarrages suivants.
- GRUB prend les frappes lentement et redessine son écran avec retard : une ligne tapée n'est apparue que quelques secondes après la fin de la saisie, un changement de sélection jusqu'à une dizaine de secondes après, et le compte à rebours affiché était en retard sur le vrai. Reprendre une capture avant de valider, et arrêter le compte à rebours (une touche) sans attendre de le voir.
- Dans le BIOS essayé, un déplacement de souris envoyé juste derrière le retour au coin est perdu ; le serveur attend 150 ms (perte constatée sans pause, plus aucune à partir de 50 ms). Un autre BIOS peut demander une autre valeur (`HOME_PAUSE_S` dans [src/mcp_kvm/pointer.py](src/mcp_kvm/pointer.py)).
- La molette n'existe pas en mode souris relative : utiliser les flèches et Page précédente/suivante.

- Le clavier envoie des positions de touches : `KVM_LAYOUT` doit correspondre à la disposition réglée sur la cible, sinon le texte arrive faux (« notepad » tapé en `us` sur une cible française donne « notepqd »). Deux dispositions sont fournies : `us` et `fr`. Une cible garde la sienne tant qu'un système tourne ; un BIOS et GRUB lisent en général les touches en `us` : l'agent passe alors en `us` avec `set_keyboard_layout`.
- Dans un raccourci avec Ctrl, Alt ou Win, un chiffre désigne sa touche : en `fr`, `ctrl+1` envoie Ctrl et la touche du 1, sans Maj.
- Identifiants USB de test (`1209:0001` à `1209:0003`) : à remplacer avant toute diffusion.
