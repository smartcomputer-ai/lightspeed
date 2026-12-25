#!/usr/bin/env bash
set -Eeuo pipefail

# A product built on the runtime sets its own root and launcher.
cd "${LIGHTSPEED_DEV_ROOT:-$(dirname "${BASH_SOURCE[0]}")}"

fail() {
  printf '\ndev.sh: %s\n' "$1" >&2
  if [[ -n "${2:-}" ]]; then printf '\nNext: %s\n' "$2" >&2; fi
  exit 1
}

bootstrap_step="checking local tools"
trap 'fail "Failed while ${bootstrap_step} (shell line ${LINENO})." "Review the command output above, fix the reported error, and retry."' ERR

require_command() {
  command -v "$1" >/dev/null 2>&1 || fail "$1 was not found on PATH." "Install $1 and make it available in this terminal, then retry."
}

require_command node
node_major="$(node -p 'Number(process.versions.node.split(".")[0])')"
if [[ ! "${node_major}" =~ ^[0-9]+$ ]] || (( node_major < 24 )); then
  fail "Node.js 24 or newer is required (found $(node --version))"
fi

stack="${LIGHTSPEED_DEV_STACK:-scripts/dev/stack.mjs}"
# The launcher knows its profiles, and explains a wrong command line.
needs="$(node "${stack}" --needs "$@")" || exit 1

if [[ " ${needs} " == *" docker "* ]]; then
  bootstrap_step="checking Docker"
  require_command docker
  if ! docker_check="$(docker compose version 2>&1)"; then
    printf '%s\n' "${docker_check}" >&2
    fail "Docker Compose is not available." "Install Docker Compose v2, then check docker compose version."
  fi
  if ! docker_check="$(docker info 2>&1)"; then
    printf '%s\n' "${docker_check}" >&2
    fail "Could not connect to the Docker daemon." "Start Docker and check docker info. If it is already running, check your Docker context and socket permissions."
  fi
fi

if [[ " ${needs} " == *" cargo "* ]]; then
  require_command cargo
fi

if [[ " ${needs} " == *" node "* ]]; then
  bootstrap_step="checking npm workspace dependencies"
  require_command npm
  lock_hash="$(node -e '
    const fs = require("node:fs");
    const crypto = require("node:crypto");
    process.stdout.write(crypto.createHash("sha256").update(fs.readFileSync(process.argv[1])).digest("hex"));
  ' package-lock.json)"
  stamp_path=".lightspeed/dev-npm-lock.sha256"
  stamped_hash=""
  if [[ -f "${stamp_path}" ]]; then
    stamped_hash="$(<"${stamp_path}")"
  fi
  if [[ ! -x node_modules/.bin/tsx || ! -x node_modules/.bin/vite || ! -x node_modules/.bin/astro || "${stamped_hash}" != "${lock_hash}" ]]; then
    echo "[bootstrap] Installing root npm workspace dependencies..."
    if ! npm install; then
      fail "Could not install npm workspace dependencies." "Check npm's error above for registry, network, or filesystem problems. Fix it and retry npm install from the repository root."
    fi
    mkdir -p "$(dirname "${stamp_path}")"
    lock_hash="$(node -e '
      const fs = require("node:fs");
      const crypto = require("node:crypto");
      process.stdout.write(crypto.createHash("sha256").update(fs.readFileSync(process.argv[1])).digest("hex"));
    ' package-lock.json)"
    printf '%s\n' "${lock_hash}" > "${stamp_path}"
  fi
fi

exec node "${stack}" "$@"
