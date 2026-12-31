#!/bin/sh
# Installs the PintailDB shell, `pintaildb`, from a GitHub release (Linux and macOS):
#
#   wget -qO- https://pintaildb.github.io/pintaildb/install.sh | bash
#   curl -fsSL https://pintaildb.github.io/pintaildb/install.sh | bash
#
# It goes to ~/.local/bin, or to /usr/local/bin when run as root. Running it again updates it. Settings:
#
#   PINTAILDB_INSTALL_DIR   the directory to install to
#   PINTAILDB_VERSION       the release to install, such as 0.2.10 (the latest by default)
#   PINTAILDB_X86_64_V3     0 installs the plain x86-64 build on Linux even where the processor runs the faster v3 one
set -eu

REPO="pintaildb/pintaildb"
RELEASES="https://github.com/$REPO/releases"

say() { printf '%s\n' "$*"; }
fail() { printf 'pintaildb install: %s\n' "$*" >&2; exit 1; }
has() { command -v "$1" >/dev/null 2>&1; }

# The release archive's name for this system.
detect_target() {
    os=$(uname -s)
    arch=$(uname -m)
    case "$os" in
        Darwin)
            # A shell running under Rosetta says x86_64 on Apple silicon
            if [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = 1 ]; then arch=arm64; fi
            system=apple-darwin ;;
        Linux)
            if [ -f /etc/alpine-release ]; then
                fail "the release binaries need glibc, which Alpine doesn't have. Build from source instead: https://github.com/$REPO#install"
            fi
            system=unknown-linux-gnu ;;
        MINGW* | MSYS* | CYGWIN*) fail "on Windows, download the .zip from $RELEASES/latest" ;;
        *) fail "there is no release binary for $os" ;;
    esac
    case "$arch" in
        x86_64 | amd64) cpu=x86_64 ;;
        arm64 | aarch64) cpu=aarch64 ;;
        *) fail "there is no release binary for $os on $arch" ;;
    esac
    target="$cpu-$system"
    # the build for x86-64-v3 processors, where there is one (fallback: the plain one)
    fast_target=""
    if [ "$target" = x86_64-unknown-linux-gnu ] && [ "${PINTAILDB_X86_64_V3:-1}" != 0 ] && has_x86_64_v3; then
        fast_target=x86_64-v3-unknown-linux-gnu
    fi
}

# Whether the processor has all of x86-64-v3, as Linux lists it (LZCNT is `abm`). The kernel lists avx only when it
# saves the AVX registers, so a listed avx2 can be used.
has_x86_64_v3() {
    flags=$(grep -m 1 '^flags' /proc/cpuinfo 2>/dev/null) || return 1
    for flag in avx avx2 bmi1 bmi2 fma f16c movbe abm; do
        case " ${flags#*:} " in *" $flag "*) ;; *) return 1 ;; esac
    done
}

# The latest release's tag, from where /releases/latest redirects (unlike the API, this has no low rate limit).
latest_version() {
    if has curl; then
        curl -fsSLI -o /dev/null -w '%{url_effective}\n' "$RELEASES/latest"
    else
        wget -S --spider "$RELEASES/latest" 2>&1
    fi | sed -n 's|.*/releases/tag/\(v[0-9A-Za-z.+-]*\).*|\1|p' | head -n 1
}

# download URL FILE
download() {
    if has curl; then
        curl -fL --progress-bar -o "$2" "$1"
    elif wget --help 2>&1 | grep -q -e --show-progress; then
        wget -q --show-progress -O "$2" "$1"
    else
        wget -O "$2" "$1"
    fi
}

# exists URL
exists() {
    if has curl; then curl -fsSLI -o /dev/null "$1" 2>/dev/null; else wget -q --spider "$1" 2>/dev/null; fi
}

# Whether tar unpacks .tar.xz here: macOS's does by itself, GNU tar and BusyBox's may need the xz command.
has_xz() { has xz || [ "$(uname -s)" = Darwin ]; }

# The SHA-256 GitHub recorded for the archive; empty if its API can't be reached or is rate limited.
published_sha256() {
    url="https://api.github.com/repos/$REPO/releases/tags/$version"
    if has curl; then curl -fsSL "$url" 2>/dev/null; else wget -qO- "$url" 2>/dev/null; fi |
        tr ',' '\n' |
        awk -v archive="\"$archive\"" '
            /"name":/ { found = index($0, archive) > 0 }
            found && /"digest":/ && sub(/.*sha256:/, "") { sub(/".*/, ""); print; exit }'
}

file_sha256() {
    if has sha256sum; then sha256sum "$1"; elif has shasum; then shasum -a 256 "$1"; fi | cut -d ' ' -f 1
}

main() {
    has curl || has wget || fail "curl or wget is needed"
    has tar || fail "tar is needed"
    detect_target

    version="${PINTAILDB_VERSION:-}"
    if [ -z "$version" ]; then
        version=$(latest_version)
        [ -n "$version" ] || fail "couldn't find the latest release at $RELEASES"
    fi
    version="v${version#v}"

    if [ -n "${PINTAILDB_INSTALL_DIR:-}" ]; then
        dir="$PINTAILDB_INSTALL_DIR"
    elif [ "$(id -u)" = 0 ]; then
        dir=/usr/local/bin
    else
        dir="$HOME/.local/bin"
    fi
    mkdir -p "$dir" || fail "couldn't create $dir"
    dir=$(cd "$dir" && pwd)
    [ -w "$dir" ] || fail "can't write to $dir: set PINTAILDB_INSTALL_DIR to another directory"

    # Releases up to 0.1.3 have no x86-64-v3 build
    if [ -n "$fast_target" ] && exists "$RELEASES/download/$version/pintaildb-$version-$fast_target.tar.xz"; then
        target="$fast_target"
    fi
    name="pintaildb-$version-$target"
    # Releases up to 0.1.1 are .tar.gz, later ones .tar.xz
    archive="$name.tar.xz"
    if ! exists "$RELEASES/download/$version/$archive"; then
        archive="$name.tar.gz"
    elif ! has_xz; then
        fail "xz is needed to unpack the release: install it (the package is xz-utils on Debian and Ubuntu, xz on Fedora) and run this again"
    fi
    staged="$dir/.pintaildb.$$"
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp" "$staged"' EXIT
    trap 'exit 1' HUP INT TERM

    say "Downloading PintailDB $version for $target"
    download "$RELEASES/download/$version/$archive" "$tmp/$archive" ||
        fail "couldn't download PintailDB $version for $target from $RELEASES"

    expected=$(published_sha256 || true)
    actual=$(file_sha256 "$tmp/$archive")
    if [ -z "$expected" ] || [ -z "$actual" ]; then
        say "Note: the checksum was not checked (GitHub's API or a SHA-256 tool is not available)"
    elif [ "$expected" != "$actual" ]; then
        fail "the checksum of $archive is $actual, not $expected"
    fi

    tar -xf "$tmp/$archive" -C "$tmp" "$name/bin/pintaildb" || fail "couldn't unpack $archive"

    # Try it before it replaces an installed one. The rename leaves a running shell its old file.
    cp "$tmp/$name/bin/pintaildb" "$staged"
    chmod 755 "$staged"
    "$staged" -c "SELECT 42" </dev/null >/dev/null ||
        if [ "$target" = "$fast_target" ]; then
            fail "the downloaded shell doesn't run on this system: run this again with PINTAILDB_X86_64_V3=0 for the build that runs on any x86-64"
        else
            fail "the downloaded shell doesn't run on this system (on Linux it needs glibc 2.35 or later)"
        fi
    mv -f "$staged" "$dir/pintaildb"

    say "Installed $dir/pintaildb"
    case ":$PATH:" in
        *":$dir:"*)
            found=$(command -v pintaildb || true)
            if [ "$found" = "$dir/pintaildb" ]; then
                say "Run it with: pintaildb"
            else
                say "Note: $found comes first on your PATH"
            fi ;;
        *)
            say "$dir is not on your PATH. Add this line to your shell's startup file (~/.zshrc or ~/.bashrc):"
            say "  export PATH=\"$dir:\$PATH\"" ;;
    esac
}

# Last, so that a download of this script that was cut short runs nothing
main
