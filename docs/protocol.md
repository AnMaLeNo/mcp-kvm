# Protocole des cartes

Le serveur envoie des lignes de texte ASCII terminées par `\n` ; la carte répond une ligne à chacune : `ok`, `ok <données>` ou `err <raison>`. Une ligne fait 700 caractères au plus.

La carte pont passe telles quelles à la carte cible, par le fil, les lignes reçues sur son port série, et rend ses réponses. Elle garde pour elle celles qui commencent par `!`.

Tout ce protocole est dans [crates/protocol](../crates/protocol), partagé par le serveur, les firmwares et le banc d'essai.

## Trames

Le fil n'a ni parité ni contrôle : un caractère abîmé y est possible, et `t 0204` lu `t 0205` tape une autre lettre. Le serveur envoie donc ses commandes en trames :

```
#0007 t 0204*19cd
```

- `#`, un numéro de quatre chiffres hexadécimaux, une espace, la commande, `*`, une somme de contrôle ;
- la somme est un CRC-16/CCITT-FALSE de tout ce qui précède `*`, `#` compris ;
- la réponse est une trame du même numéro.

Une carte ne refait pas une commande dont elle vient de traiter le numéro : elle redonne la même réponse. Une commande dont la réponse s'est perdue peut ainsi être renvoyée sans rien taper deux fois. Ce qui précède une trame juste est ignoré : un parasite sur le fil au repos y laisse des caractères. Une ligne qui commence ou finit comme une trame sans en contenir une juste reçoit `err damaged`, sans numéro. Un `sync` renvoyé pendant qu'il attend encore reçoit `wait`.

Une autre ligne est prise comme elle est : les cartes restent utilisables à la main, depuis un terminal série. Les cartes d'avant la version 1.0 ne connaissent que cette forme et répondent `err unknown command` à une trame. Comme une ligne abîmée peut recevoir la même réponse, le serveur ne conclut qu'après leur avoir demandé leur version sans trame.

Les commandes `!` vont toujours sans trame : elles ne passent que par l'USB, qui a ses propres contrôles.

## Commandes de la carte cible

Les rapports clavier et souris sont mis en file et remis un par un, dans l'ordre : un appui suivi d'un relâchement n'est jamais fusionné. `ok` veut dire « mis en file » ; `sync` attend que la cible ait tout pris.

| Commande | Effet |
|---|---|
| `ping` | `ok mcp-kvm <version>` |
| `info` | État, voir plus bas |
| `k [mods [touche ...]]` | Fixe tout l'état du clavier, en octets hexadécimaux : modificateurs, puis jusqu'à 6 codes HID. `k` seul relâche tout |
| `t mmkk [mmkk ...]` | Tape des frappes : modificateurs puis code HID. Les modificateurs sont enfoncés avant la touche, et gardés entre deux frappes qui les partagent. 128 frappes au plus par ligne |
| `p boutons x y` | Pointeur absolu : boutons en hexadécimal (1 gauche, 2 droit, 4 milieu), x et y de 0 à 32767 |
| `m boutons dx dy` | Souris relative : déplacements de -127 à 127 |
| `w dy [dx]` | Molettes, de -127 à 127. `dy` positif va vers le haut, `dx` positif vers la droite |
| `r` | Relâche ce qui est tenu, sans bouger le curseur |
| `sync` | Répond `ok up=<ms>` quand la cible a tout pris. `err timeout` si elle n'a rien pris pendant 5 s, ou si elle a redémarré avant d'avoir tout pris : le reste est oublié, y compris le rapport déjà confié à l'USB, et tout est relâché. Il n'y a pas de limite en tout : un chargeur de démarrage peut ne prendre qu'une frappe toutes les 130 ms. `up` est l'âge de la carte : si elle a démarré après le début de l'envoi, elle n'a pas reçu ce qui précède |
| `echo <texte>` | Renvoie le texte, pour éprouver la liaison |
| `fw …` | Nouveau firmware, voir plus bas |
| `reboot`, `bootsel` | Redémarre sur le firmware, ou dans le chargeur USB de la puce (disque `RPI-RP2`) |

Modificateurs : `01` Ctrl gauche, `02` Maj gauche, `04` Alt gauche, `08` Win gauche, `10` Ctrl droit, `20` Maj droite, `40` AltGr, `80` Win droit.

`info` donne `ver` ; `mounted` et `suspended` (la cible a mis la carte en service, ou en veille) ; `enum`, le nombre de fois où elle l'a mise en service, qui change à chaque redémarrage ; `boot`, deux chiffres, clavier puis souris, à 1 si elle a demandé le protocole de démarrage ; `leds` (1 Verr Num, 2 Verr Maj, 4 Arrêt défil) ; `kq`, `pq`, `mq`, ce qui attend pour le clavier, le pointeur et la souris ; `up`, en ms ; `fw`, l'état du firmware : `confirmed`, `trial` (à l'essai) ou `reverted` (le nouveau n'a pas convenu, celui-ci est l'ancien).

Une touche ou un bouton tenu est relâché de lui-même après 10 s sans commande : le serveur, ou le fil, peut disparaître au milieu d'une action.

## Commandes de la carte pont

`!ping`, `!info` (avec `wire`, le niveau de la ligne, 1 au repos), `!fw …`, `!reboot` et `!bootsel`, comme ci-dessus. `!selftest` envoie 32 caractères sur le fil et compte ceux qui se relisent intacts.

## Le fil

115200 bauds, 8N1, chacun son tour : le pont envoie une ligne, la carte cible répond.

## Nouveau firmware

| Commande | Effet |
|---|---|
| `fw begin <taille> <crc32>` | Annonce une image : taille en décimal, somme en hexadécimal |
| `fw data <position> <octets>` | Un morceau, en hexadécimal : 256 octets au plus, dans l'ordre. Le dernier reçu peut être renvoyé |
| `fw end` | Vérifie l'image entière, l'installe et redémarre |
| `fw keep` | Garde le firmware à l'essai. Le serveur l'envoie une fois qu'il l'a entendu répondre |

La mémoire flash est partagée entre un chargeur ([firmware/boot](../firmware/boot)), qui ne change jamais, et deux places de 96 Ko : celle du firmware et une de réserve, où le nouveau est reçu. Au redémarrage, le chargeur échange les deux. Le nouveau est à l'essai tant qu'il n'a pas reçu `fw keep`, qui prouve qu'il entend et qu'on l'entend. S'il ne démarre pas, se fige, ou ne le reçoit pas dans la minute, le chargeur refait l'échange en sens inverse.

## Reprise sans toucher aux cartes

- Une frappe réveille un ordinateur en veille, s'il l'a permis à la carte. La puce signale le réveil d'un ordinateur, mais pas quand c'est la carte qui l'a demandé : la carte s'en aperçoit aux trames numérotées que l'ordinateur envoie chaque milliseconde quand il est éveillé.
- Une carte qui se fige est redémarrée par son chien de garde au bout de 3 s.
- Ouvrir un port série de carte à 1200 bauds la redémarre dans le chargeur USB de la puce, sans passer par les commandes.
