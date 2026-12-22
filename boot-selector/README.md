# Sélecteur de démarrage

Un mini-système Linux qui démarre en premier à chaque allumage du PC, demande à un broker MQTT sur quel système démarrer, l'indique au BIOS et redémarre. Il sert à choisir à distance entre plusieurs systèmes installés sur la même machine, sans clavier ni menu.

```
allumage ─► BIOS ─► sélecteur ─► lit « <topic>/target » sur le broker
                        │         écrit le « prochain démarrage » du BIOS
                        └─► redémarre ─► BIOS ─► le système voulu, lancé directement
```

Le système voulu est lancé par le BIOS lui-même, pas par un chargeur intermédiaire : pour Windows, rien ne distingue ce démarrage d'un démarrage ordinaire.

## Ce qu'il fait, dans l'ordre

1. GRUB (signé) charge le noyau (signé) du système où le sélecteur a été construit, et une image mémoire de quelques mégaoctets. Secure Boot reste actif, rien n'est à signer.
2. `boot-selector`, seul programme de cette image avec `wpa_supplicant`, charge les pilotes et ouvre la partition du sélecteur, où il tient son journal.
3. Il cherche le broker par toutes les cartes réseau à la fois, en filaire et en Wi-Fi. La première réponse compte.
4. Il lit le message retenu `<topic>/target`, trouve l'entrée du BIOS qui porte le nom associé, écrit la variable `BootNext`, laisse son compte rendu sur `<topic>/status`, et redémarre.

Il ne monte jamais les disques des autres systèmes.

## Quand quelque chose ne va pas

| Situation | Comportement |
|---|---|
| Pas de réseau, broker muet, aucun souhait, souhait inconnu | démarre le système de repli (`fallback`) et le dit dans son compte rendu |
| Le système voulu ne démarre pas : trois fois de suite, le BIOS revient au sélecteur en moins d'une minute et demie | de même ; si c'est le système de repli, rend la main au BIOS, qui lance l'entrée suivante de son ordre |
| Le noyau ou l'image manque, ou sa signature est refusée | GRUB rend la main au BIOS, de même |
| Broker lent ou introuvable au premier essai | recommence jusqu'à `patience_seconds` (30 s par défaut) |
| Réglages de la partition illisibles | prend ceux de l'image, et le dit dans son journal |
| Le sélecteur n'est pas allé au bout (plantage, coupure, plus de 100 s) | au démarrage suivant, son GRUB rend la main au BIOS, qui lance l'entrée suivante de son ordre ; le sélecteur réessaie la fois d'après |

Le journal du dernier passage est dans `selector-last.log`, à la racine de la partition du sélecteur.

## Contrat MQTT

- `<topic>/target`, retenu : texte brut, un identifiant (`windows`, `ubuntu`, `agent`…). Écrit par l'application qui pilote le PC.
- `<topic>/status`, retenu : JSON écrit par le sélecteur, `{"event":"selected","target":"<id>","source":"mqtt"}`, ou `"source":"fallback"` avec un champ `reason`.

## Construire et installer

Sur un Ubuntu ou un Debian de la machine à démarrer. Le sélecteur en reprend le noyau et le chargeur signés, les pilotes des cartes réseau présentes, et le réseau Wi-Fi que NetworkManager utilise.

```sh
cargo xtask selector                                  # écrit target/selector/boot-selector
cp boot-selector/selector.example.toml selector.toml  # puis régler les adresses et les systèmes
target/selector/boot-selector check --settings selector.toml          # lit le souhait et les entrées du BIOS, sans rien changer
sudo target/selector/boot-selector install --settings selector.toml
```

`install` écrit sur la partition FAT étiquetée `SELECTOR` (512 Mo suffisent, type « EFI system ») ; le noyau et l'image d'avant restent dans son dossier `previous/`. Il reste à créer l'entrée du BIOS, une fois :

```sh
sudo efibootmgr -c -d /dev/disk/by-id/<disque> -p <numéro de la partition> -L selector -l '\EFI\ubuntu\shimx64.efi'
```

Les réglages se changent ensuite directement dans `selector.toml`, à la racine de la partition, sans rien reconstruire. Il faut reconstruire quand le mot de passe du Wi-Fi ou une carte réseau change ; `--no-wifi` s'en tient au filaire, et `--wifi-config` prend un fichier de `wpa_supplicant` tout fait.

L'image contient le mot de passe du Wi-Fi.

## Deux pièges rencontrés

**L'ordre de démarrage peut appartenir au BIOS.** Sur la carte mère essayée (MSI B550), l'ordre écrit par `efibootmgr` ou par Windows est défait au démarrage suivant : la carte tient sa propre liste. Il faut y placer le sélecteur à la main, dans *Settings › Boot › UEFI Hard Disk Drive BBS Priorities*. Les entrées y sont nommées d'après leur chargeur (trois lignes « ubuntu » ici), pas d'après leur libellé.

**La découverte d'adresses peut ne pas passer entre deux clients Wi-Fi.** Sur le réseau essayé, le PC et le broker, tous deux en Wi-Fi, ne se trouvaient pas (requêtes ARP non relayées par la box), alors que le trafic direct passait. On donne alors l'adresse matérielle du broker au sélecteur, qui la vérifie par une requête directe et se présente ainsi à lui :

```toml
[neighbours]
"192.168.1.101" = "aa:bb:cc:dd:ee:ff"
```

## État des essais

Essayé en entier dans une machine virtuelle avec Secure Boot, de l'installation au lancement du bon système : souhait suivi, inconnu ou absent, broker muet, pas de réseau, réglages illisibles, passage précédent interrompu, système voulu ou de repli qui ne démarre pas, noyau ou image absents, noyau altéré ; en filaire, et en Wi-Fi (WPA2 et WPA3) avec des radios simulées par le noyau. Le souhait y est lu environ 1,2 s après le lancement du noyau en filaire.

Pas encore installé sur le PC, où tourne la version d'avant (scripts shell). Avec elle : souhait lu 7,8 s après le lancement du noyau par le Wi-Fi, et 57 s de l'ordre de redémarrage au système voulu, contre une trentaine sans sélecteur (second passage par l'écran du BIOS).
