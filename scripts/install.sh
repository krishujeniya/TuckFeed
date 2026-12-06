#!/usr/bin/env bash
set -euo pipefail

PROJECT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
chmod 700 "${PROJECT_DIR}/bin" "${PROJECT_DIR}/scripts" "${PROJECT_DIR}/assets/generated"
chmod 700 "${PROJECT_DIR}/bin/tuckfeed" "${PROJECT_DIR}/scripts/install.sh"
find "${PROJECT_DIR}/src" "${PROJECT_DIR}/tests" -type f -name '*.rs' -exec chmod 600 {} +

if [[ ! -x "${PROJECT_DIR}/target/release/tuckfeed" ]]; then
    (cd "${PROJECT_DIR}" && cargo build --release)
fi

mkdir -p "${HOME}/.local/bin"
rm -f "${HOME}/.local/bin/kick-stream"
ln -sfn "${PROJECT_DIR}/bin/tuckfeed" "${HOME}/.local/bin/tuckfeed"
echo "[ok] Installed TuckFeed CLI symlink: ${HOME}/.local/bin/tuckfeed -> ${PROJECT_DIR}/bin/tuckfeed"
exec "${HOME}/.local/bin/tuckfeed" --check
