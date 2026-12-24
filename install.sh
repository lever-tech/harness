#!/bin/sh
# Installs lh, and updates it: the release for this machine, checked against
# its published checksum.
#
#   curl -fsSL https://raw.githubusercontent.com/lever-tech/harness/main/install.sh | sh
#
# LH_VERSION  the release, as 0.1.0: the latest unless said
# LH_INSTALL  the directory lh goes in: ~/.local/bin unless said
# LH_RELEASES where releases are, for a mirror
set -eu

fail() {
    echo "install lh: $1" >&2
    exit 1
}

# Read whole before anything runs, so that a download cut short does nothing.
main() {
    releases=${LH_RELEASES:-https://github.com/lever-tech/harness/releases}
    into=${LH_INSTALL:-$HOME/.local/bin}
    case $into in
        /*) ;;
        *) into=$PWD/$into ;;
    esac

    case $(uname -s) in
        Linux) os=linux ;;
        Darwin) os=macos ;;
        *) fail "there is no release for $(uname -s)" ;;
    esac
    case $(uname -m) in
        x86_64 | amd64) cpu=x86_64 ;;
        aarch64 | arm64) cpu=aarch64 ;;
        *) fail "there is no release for $(uname -m)" ;;
    esac

    version=${LH_VERSION:-}
    if [ -z "$version" ]; then
        latest=$(curl -fsSL -o /dev/null -w '%{url_effective}' "$releases/latest") ||
            fail "no release found at $releases"
        version=${latest##*/v}
    fi
    case $version in
        [0-9]*.[0-9]*.[0-9]*) ;;
        *) fail "no release found at $releases" ;;
    esac

    name=lh-$version-$os-$cpu
    scratch=$(mktemp -d)
    trap 'rm -rf "$scratch"' EXIT
    trap 'exit 1' HUP INT TERM

    for file in "$name.tar.gz" "$name.tar.gz.sha256"; do
        curl -fsSL -o "$scratch/$file" "$releases/download/v$version/$file" ||
            fail "cannot download $file"
    done

    cd "$scratch"
    if command -v sha256sum >/dev/null; then
        sha256sum -c "$name.tar.gz.sha256" >/dev/null || fail "the checksum does not match"
    else
        shasum -a 256 -c "$name.tar.gz.sha256" >/dev/null || fail "the checksum does not match"
    fi
    tar -xzf "$name.tar.gz"

    # Put beside the old one and renamed over it: a running lh keeps its file.
    mkdir -p "$into"
    cp "$name/lh" "$into/.lh.new"
    chmod 755 "$into/.lh.new"
    mv -f "$into/.lh.new" "$into/lh"
    echo "lh $version is in $into"

    case ":$PATH:" in
        *":$into:"*) ;;
        *) echo "Add $into to your PATH to run it as lh." ;;
    esac
}

main
