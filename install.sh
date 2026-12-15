#!/bin/sh
# Installs a prebuilt `tug` binary from GitHub Releases with SHA256 verification.
#
# Environment overrides:
#   TUG_VERSION      Release tag to install (default: latest release)
#   TUG_INSTALL_DIR  Destination directory (default: $HOME/.local/bin)

set -eu

REPO="nazimamin/tug"
INSTALL_DIR="${TUG_INSTALL_DIR:-${HOME}/.local/bin}"

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

need_cmd() {
    command -v "$1" >/dev/null 2>&1 || die "required command not found: $1"
}

detect_target() {
    os=$(uname -s)
    arch=$(uname -m)

    case "${os}:${arch}" in
        Darwin:arm64 | Darwin:aarch64)
            printf '%s\n' "aarch64-apple-darwin"
            ;;
        Linux:x86_64 | Linux:amd64)
            printf '%s\n' "x86_64-unknown-linux-gnu"
            ;;
        Linux:aarch64 | Linux:arm64)
            printf '%s\n' "aarch64-unknown-linux-gnu"
            ;;
        *)
            die "no prebuilt binary for ${os}/${arch}; install from source with cargo install --locked --git https://github.com/${REPO} tug"
            ;;
    esac
}

resolve_version() {
    if [ -n "${TUG_VERSION:-}" ]; then
        case "${TUG_VERSION}" in
            v*) version="${TUG_VERSION}" ;;
            *) version="v${TUG_VERSION}" ;;
        esac
    else
        latest_url=$(curl -fsSL --proto '=https' --tlsv1.2 -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest") \
            || die "could not resolve latest release from GitHub"
        case "${latest_url}" in
            */releases/tag/*) version="${latest_url##*/releases/tag/}" ;;
            *) die "unexpected latest release URL: ${latest_url}" ;;
        esac
    fi

    case "${version}" in
        "" | *[!0-9A-Za-z._-]* | v)
            die "invalid release version: ${version}"
            ;;
    esac
    printf '%s\n' "${version}"
}

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        die "neither sha256sum nor shasum is available to verify the download"
    fi
}

main() {
    need_cmd curl
    need_cmd tar
    need_cmd awk
    need_cmd mktemp

    target=$(detect_target)
    version=$(resolve_version)
    stem="tug-${version}-${target}"
    archive="${stem}.tar.gz"
    base_url="https://github.com/${REPO}/releases/download/${version}"

    tmp_dir=$(mktemp -d "${TMPDIR:-/tmp}/tug-install.XXXXXX")
    trap 'rm -rf "${tmp_dir}"' EXIT INT TERM HUP

    printf 'Downloading %s (%s)...\n' "${archive}" "${version}" >&2
    curl -fsSL --proto '=https' --tlsv1.2 -o "${tmp_dir}/${archive}" "${base_url}/${archive}" \
        || die "failed to download ${base_url}/${archive}"
    curl -fsSL --proto '=https' --tlsv1.2 -o "${tmp_dir}/SHA256SUMS.txt" "${base_url}/SHA256SUMS.txt" \
        || die "failed to download ${base_url}/SHA256SUMS.txt"

    expected=$(awk -v file="${archive}" '{ sub(/^\*/, "", $2); if ($2 == file) { print $1; exit } }' "${tmp_dir}/SHA256SUMS.txt")
    [ -n "${expected}" ] || die "checksum for ${archive} not found in SHA256SUMS.txt"

    actual=$(sha256_file "${tmp_dir}/${archive}")
    [ "${actual}" = "${expected}" ] \
        || die "checksum mismatch for ${archive} (expected ${expected}, got ${actual})"

    tar -xzf "${tmp_dir}/${archive}" -C "${tmp_dir}"
    bin_src="${tmp_dir}/${stem}/tug"
    [ -f "${bin_src}" ] || die "archive did not contain ${stem}/tug"

    mkdir -p "${INSTALL_DIR}"
    staged=$(mktemp "${INSTALL_DIR}/.tug.XXXXXX")
    trap 'rm -rf "${tmp_dir}" "${staged}"' EXIT INT TERM HUP
    cp "${bin_src}" "${staged}"
    chmod 0755 "${staged}"
    mv -f "${staged}" "${INSTALL_DIR}/tug"

    installed_version=$("${INSTALL_DIR}/tug" --version)
    printf 'Installed %s to %s/tug\n' "${installed_version}" "${INSTALL_DIR}"

    case ":${PATH}:" in
        *":${INSTALL_DIR}:"*) ;;
        *)
            printf '\nAdd %s to your PATH:\n  export PATH="%s:$PATH"\n' "${INSTALL_DIR}" "${INSTALL_DIR}" >&2
            ;;
    esac

    printf "\nRun 'tug setup' to connect your accounts and configure your shell.\n" >&2
}

main "$@"
