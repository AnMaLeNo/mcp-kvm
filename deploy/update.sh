#!/usr/bin/env bash
# Met à jour mcp-kvm sur cette machine : récupère, réinstalle les dépendances, relance le service.
# Une action en cours sur la cible est interrompue ; en redémarrant, le serveur relâche touches et boutons.
set -euo pipefail
REPO="$(dirname "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")")"
cd "$REPO"
avant="$(git rev-parse --short HEAD)"
"${GIT:-git}" pull -q --ff-only
.venv/bin/pip install -q -e .
systemctl --user restart mcp-kvm
echo "mcp-kvm : $avant -> $(git rev-parse --short HEAD), relancé"
