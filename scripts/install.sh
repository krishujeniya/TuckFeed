#!/usr/bin/env bash
set -euo pipefail

REPO_URL="https://github.com/krishujeniya/TuckFeed.git"
DEFAULT_INSTALL_DIR="${TUCKFEED_INSTALL_DIR:-${HOME}/.local/share/tuckfeed-repo}"

SCRIPT_PATH="${BASH_SOURCE[0]:-}"
PROJECT_DIR=""
if [[ -n "${SCRIPT_PATH}" && -f "${SCRIPT_PATH}" ]]; then
    CANDIDATE_DIR="$(cd "$(dirname "${SCRIPT_PATH}")/.." && pwd)"
    if [[ -f "${CANDIDATE_DIR}/streamer/Cargo.toml" ]]; then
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

STREAMER_DIR="${PROJECT_DIR}/streamer"
CLIPPER_DIR="${PROJECT_DIR}/clipper"

for rcmd in ffmpeg scrcpy adb; do
    if ! command -v "${rcmd}" >/dev/null 2>&1; then
        echo "[warn] Runtime dependency '${rcmd}' not found in PATH."
    fi
done

mkdir -p "${STREAMER_DIR}/assets/generated"
chmod 700 "${STREAMER_DIR}/bin" "${PROJECT_DIR}/scripts" "${STREAMER_DIR}/assets/generated"
chmod 700 "${STREAMER_DIR}/bin/tuckfeed" "${PROJECT_DIR}/scripts/install.sh"
find "${STREAMER_DIR}/src" "${STREAMER_DIR}/tests" -type f -name '*.rs' -exec chmod 600 {} +
if [[ -d "${CLIPPER_DIR}/src" ]]; then
    find "${CLIPPER_DIR}/src" "${CLIPPER_DIR}/tests" -type f -name '*.py' -exec chmod 600 {} +
fi

echo "[*] Building TuckFeed streamer release binary..."
(cd "${STREAMER_DIR}" && cargo build --release)

mkdir -p "${HOME}/.local/bin"
ln -sfn "${STREAMER_DIR}/bin/tuckfeed" "${HOME}/.local/bin/tuckfeed"
echo "[ok] Installed TuckFeed streamer CLI: ${HOME}/.local/bin/tuckfeed -> ${STREAMER_DIR}/bin/tuckfeed"

if command -v uv >/dev/null 2>&1 && [[ -f "${CLIPPER_DIR}/pyproject.toml" ]]; then
    echo "[*] Syncing Kick live clipper environment (uv)..."
    (cd "${CLIPPER_DIR}" && uv sync --locked)
    ln -sfn "${CLIPPER_DIR}/.venv/bin/kick-clipper" "${HOME}/.local/bin/kick-clipper"
    echo "[ok] Installed Kick clipper CLI: ${HOME}/.local/bin/kick-clipper -> ${CLIPPER_DIR}/.venv/bin/kick-clipper"
else
    echo "[warn] 'uv' not found; skipped clipper setup. Install uv to enable kick-clipper."
fi

case ":${PATH}:" in
    *":${HOME}/.local/bin:"*) ;;
    *)
        echo "[warn] ${HOME}/.local/bin is not in your PATH."
        echo "       Add this to ~/.bashrc or ~/.zshrc: export PATH=\"\${HOME}/.local/bin:\${PATH}\""
        ;;
esac

if [[ ! -f "${HOME}/.config/tuckfeed/service.json" && ! -f "${STREAMER_DIR}/config/local/service.json" ]]; then
    echo "[next] Run 'tuckfeed -i' to configure Kick / YouTube, then 'tuckfeed -c'."
else
    echo "[next] Run 'tuckfeed' (toggle [c] Cam, [v] Mic, [x] Auto-Clip live) or 'tuckfeed --auto-clip'."
fi
