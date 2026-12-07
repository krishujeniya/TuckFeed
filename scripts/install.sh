#!/usr/bin/env bash
set -euo pipefail

REPO_URL="https://github.com/krishujeniya/TuckFeed.git"
DEFAULT_INSTALL_DIR="${TUCKFEED_INSTALL_DIR:-${HOME}/.local/share/tuckfeed}"

SCRIPT_PATH="${BASH_SOURCE[0]:-}"
PROJECT_DIR=""
if [[ -n "${SCRIPT_PATH}" && -f "${SCRIPT_PATH}" ]]; then
    CANDIDATE_DIR="$(cd "$(dirname "${SCRIPT_PATH}")/.." && pwd)"
    if [[ -f "${CANDIDATE_DIR}/Cargo.toml" ]]; then
        PROJECT_DIR="${CANDIDATE_DIR}"
    fi
fi

for cmd in cargo rustc; do
    if ! command -v "${cmd}" >/dev/null 2>&1; then
        echo "[error] Missing '${cmd}'. Install Rust first: https://rustup.rs" >&2
        exit 1
    fi
done

if [[ -z "${PROJECT_DIR}" ]]; then
    if ! command -v git >/dev/null 2>&1; then
        echo "[error] Missing 'git'. Install git and re-run." >&2
        exit 1
    fi
    PROJECT_DIR="${DEFAULT_INSTALL_DIR}"
    mkdir -p "$(dirname "${PROJECT_DIR}")"
    if [[ -d "${PROJECT_DIR}/.git" ]]; then
        echo "[*] Updating TuckFeed in ${PROJECT_DIR}..."
        git -C "${PROJECT_DIR}" pull --ff-only origin main
    else
        echo "[*] Cloning TuckFeed into ${PROJECT_DIR}..."
        git clone --depth 1 --branch main "${REPO_URL}" "${PROJECT_DIR}"
    fi
fi

mkdir -p "${PROJECT_DIR}/assets/generated"
chmod 700 "${PROJECT_DIR}/bin" "${PROJECT_DIR}/scripts" "${PROJECT_DIR}/assets/generated"
chmod 700 "${PROJECT_DIR}/bin/tuckfeed" "${PROJECT_DIR}/scripts/install.sh"
find "${PROJECT_DIR}/src" "${PROJECT_DIR}/tests" -type f -name '*.rs' -exec chmod 600 {} +

echo "[*] Building TuckFeed release binary..."
(cd "${PROJECT_DIR}" && cargo build --release)

mkdir -p "${HOME}/.local/bin"
ln -sfn "${PROJECT_DIR}/bin/tuckfeed" "${HOME}/.local/bin/tuckfeed"
echo "[ok] Installed TuckFeed CLI: ${HOME}/.local/bin/tuckfeed -> ${PROJECT_DIR}/bin/tuckfeed"

case ":${PATH}:" in
    *":${HOME}/.local/bin:"*) ;;
    *)
        echo "[warn] ${HOME}/.local/bin is not in your PATH."
        echo "       Add this to ~/.bashrc or ~/.zshrc: export PATH=\"\${HOME}/.local/bin:\${PATH}\""
        ;;
esac

if [[ ! -f "${HOME}/.config/tuckfeed/service.json" && ! -f "${PROJECT_DIR}/config/local/service.json" ]]; then
    echo "[next] Run 'tuckfeed --init' to configure Kick / YouTube, then 'tuckfeed --check'."
else
    echo "[next] Run 'tuckfeed --check' to verify your setup, then 'tuckfeed' to stream."
fi
