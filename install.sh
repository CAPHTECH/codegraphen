#!/usr/bin/env sh
# Install prebuilt `codegraphen` binary from GitHub Releases (no Rust/cargo required).
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/CAPHTECH/codegraphen/main/install.sh | sh
#
# Optional environment variables:
#   CODEGRAPHEN_VERSION      Release tag (e.g. v0.3.0). Defaults to latest release.
#   CODEGRAPHEN_INSTALL_DIR  Destination directory. Defaults to $HOME/.local/bin.

set -eu

REPO="CAPHTECH/codegraphen"
BIN_NAME="codegraphen"
INSTALL_DIR="${CODEGRAPHEN_INSTALL_DIR:-$HOME/.local/bin}"

log() {
    printf '%s\n' "$*" >&2
}

die() {
    log "error: $*"
    exit 1
}

need_cmd() {
    command -v "$1" >/dev/null 2>&1 || die "required command not found: $1"
}

detect_target() {
    os="$(uname -s)"
    arch="$(uname -m)"

    case "$os" in
        Linux)
            case "$arch" in
                x86_64|amd64) printf '%s' "x86_64-unknown-linux-gnu" ;;
                aarch64|arm64) printf '%s' "aarch64-unknown-linux-gnu" ;;
                *) die "unsupported Linux architecture: $arch" ;;
            esac
            ;;
        Darwin)
            case "$arch" in
                arm64|aarch64) printf '%s' "aarch64-apple-darwin" ;;
                x86_64|amd64) printf '%s' "x86_64-apple-darwin" ;;
                *) die "unsupported macOS architecture: $arch" ;;
            esac
            ;;
        *)
            die "unsupported OS: $os (Windows users can download the .zip archive or run 'cargo binstall codegraphen')"
            ;;
    esac
}

resolve_version() {
    if [ -n "${CODEGRAPHEN_VERSION:-}" ]; then
        case "$CODEGRAPHEN_VERSION" in
            v*) printf '%s' "$CODEGRAPHEN_VERSION" ;;
            *) printf 'v%s' "$CODEGRAPHEN_VERSION" ;;
        esac
        return
    fi

    json="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest")"
    tag="$(printf '%s' "$json" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
    [ -n "$tag" ] || die "failed to resolve latest release tag from GitHub API"
    printf '%s' "$tag"
}

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        die "neither sha256sum nor shasum is available to verify download integrity"
    fi
}

main() {
    need_cmd curl
    need_cmd tar
    need_cmd mktemp
    need_cmd uname
    need_cmd awk
    need_cmd sed

    target="$(detect_target)"
    version="$(resolve_version)"
    archive="${BIN_NAME}-${version}-${target}.tar.gz"
    base_url="https://github.com/${REPO}/releases/download/${version}"

    tmp_dir="$(mktemp -d)"
    trap 'rm -rf "$tmp_dir"' EXIT INT TERM

    log "Downloading ${BIN_NAME} ${version} (${target})..."
    curl -fsSL "${base_url}/${archive}" -o "${tmp_dir}/${archive}"
    curl -fsSL "${base_url}/SHA256SUMS.txt" -o "${tmp_dir}/SHA256SUMS.txt"

    expected="$(awk -v file="$archive" '$2 == file || $2 == "*" file { print $1; exit }' "${tmp_dir}/SHA256SUMS.txt")"
    [ -n "$expected" ] || die "checksum entry for ${archive} not found in SHA256SUMS.txt"
    actual="$(sha256_file "${tmp_dir}/${archive}")"
    [ "$actual" = "$expected" ] || die "SHA-256 mismatch for ${archive}: expected ${expected}, got ${actual}"

    tar -xzf "${tmp_dir}/${archive}" -C "${tmp_dir}"
    [ -f "${tmp_dir}/${BIN_NAME}" ] || die "binary ${BIN_NAME} not found inside ${archive}"

    mkdir -p "$INSTALL_DIR"
    dest="${INSTALL_DIR}/${BIN_NAME}"
    stage="${dest}.tmp.$$"
    cp "${tmp_dir}/${BIN_NAME}" "$stage"
    chmod 755 "$stage"
    mv -f "$stage" "$dest"

    installed_ver="$("$dest" --version 2>/dev/null || printf '%s' "$version")"
    log "Installed ${installed_ver} to ${dest}"

    case ":${PATH:-}:" in
        *":${INSTALL_DIR}:"*) ;;
        *)
            log "Note: ${INSTALL_DIR} is not in your PATH. Add:"
            log "  export PATH=\"${INSTALL_DIR}:\$PATH\""
            ;;
    esac
}

main "$@"
