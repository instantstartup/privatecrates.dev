#!/bin/sh
# Installs one of the repository's node packages from its lockfile and runs its scripts, in order:
#
#   sh scripts/pnpm.sh website check lint build
#
# pnpm is the version the package's packageManager field names, through corepack, which comes with node.
set -eu
cd "$(dirname "$0")/../$1"
shift
export COREPACK_ENABLE_DOWNLOAD_PROMPT=0 COREPACK_HOME="$HOME/.npm/_corepack"
corepack pnpm install --frozen-lockfile --store-dir "$HOME/.npm/_pnpm"
for script in "$@"; do
    corepack pnpm run "$script"
done
