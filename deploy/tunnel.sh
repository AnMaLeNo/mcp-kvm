#!/usr/bin/env bash
# Relie par SSH le mcp-kvm de cette machine et celui d'une autre, dans les deux sens : chacune trouve celui
# de l'autre sur son propre 127.0.0.1:8931. Une seule des deux a besoin d'un accès SSH à l'autre.
# Lancé par mcp-kvm-tunnel@<machine>.service. Il faut bash de l'autre côté.
set -euo pipefail
MACHINE="${1:?usage : tunnel.sh <machine> [port]}"
PORT="${2:-8931}"

# Si cette machine disparaît d'un coup (coupure de courant), l'autre ne s'en aperçoit pas seule : elle garderait
# le port pris pendant des heures et refuserait la liaison suivante. Une ligne lui est donc envoyée toutes les
# 15 s, et elle raccroche après 50 s de silence.
exec ssh -T -o BatchMode=yes -o ControlPath=none -o ConnectTimeout=10 -o ExitOnForwardFailure=yes \
    -o ServerAliveInterval=15 -o ServerAliveCountMax=3 \
    -L "127.0.0.1:$PORT:127.0.0.1:8930" -R "127.0.0.1:$PORT:127.0.0.1:8930" \
    "$MACHINE" 'while read -r -t 50 _; do :; done; kill "$PPID"' < <(while sleep 15 && echo 2>/dev/null; do :; done)
