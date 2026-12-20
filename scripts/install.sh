#!/bin/sh
set -eu

repository='zzhlunark/bili-translate-proxy'
system=$(uname -s)
architecture=$(uname -m)

case "$system:$architecture" in
    Darwin:arm64|Darwin:aarch64)
        asset='index-translate-proxy-macos-arm64'
        ;;
    Darwin:x86_64)
        asset='index-translate-proxy-macos-x64'
        ;;
    Linux:x86_64|Linux:amd64)
        asset='index-translate-proxy-linux-x64'
        ;;
    Linux:aarch64|Linux:arm64)
        asset='index-translate-proxy-linux-arm64'
        ;;
    *)
        printf 'Unsupported platform: %s %s\n' "$system" "$architecture" >&2
        exit 1
        ;;
esac

install_dir=${INDEX_TRANSLATE_INSTALL_DIR:-"$HOME/.local/bin"}
install_path="$install_dir/index-translate-proxy"
temporary_path="$install_path.download.$$"

if [ -n "${INDEX_TRANSLATE_VERSION:-}" ]; then
    case "$INDEX_TRANSLATE_VERSION" in
        v[0-9]*) release_path="releases/download/$INDEX_TRANSLATE_VERSION/$asset" ;;
        *)
            printf 'INDEX_TRANSLATE_VERSION must be a release tag such as v0.3.0\n' >&2
            exit 1
            ;;
    esac
else
    release_path="releases/latest/download/$asset"
fi

url="https://github.com/$repository/$release_path"
mkdir -p "$install_dir"
cleanup() {
    rm -f "$temporary_path"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
curl --fail --location --silent --show-error --output "$temporary_path" "$url"
chmod 755 "$temporary_path"
mv -f "$temporary_path" "$install_path"
trap - EXIT HUP INT TERM

printf 'Installed to %s\n' "$install_path"
printf 'The executable is ready for login startup from this location.\n'
if [ -t 1 ] && ( : </dev/tty ) 2>/dev/null; then
    exec "$install_path" "$@" </dev/tty
fi

printf 'Open an interactive terminal and run %s to start the TUI.\n' "$install_path" >&2
