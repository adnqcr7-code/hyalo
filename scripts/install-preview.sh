#!/bin/sh
# Install (or remove) the "Veltrix — Hyalo preview" session on THIS machine, from this checkout.
#
#   scripts/install-preview.sh            build, then install with sudo
#   scripts/install-preview.sh --uninstall
#
# This installs a whole session, not just the compositor: the greeter entry, the session
# launcher, the Rust shell and its unit, and the glass tokens all come from the veltrix
# monorepo (this directory as its hyalo/). The standalone Hyalo repo does not contain
# those pieces, so from there this script refuses — before building or installing
# anything — rather than leaving a half-session the greeter cannot start. From the
# standalone repo, `cargo build --release` and `veltrix-hyalo --winit` are the way in.
# --uninstall works from either layout: removing files needs no sources.
#
# For a dev install (`install.sh --dev`): the veltrix-hyalo PACKAGE depends on the exact
# veltrix package, which a dev install removes, so it cannot go in there. This puts
# the same files in the same places the package does, and nothing else: the Hyprland
# session, its config and the shell are not touched. The greeter lists the new session the
# next time it starts.
#
# Inside the session: Ctrl+Alt+Backspace ends it (back to the greeter), Ctrl+Alt+F1…F12 switch
# VT. A crash also brings the greeter back and leaves a report in ~/.local/state/veltrix/hyalo/.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
hyalo=$(cd "$here/.." && pwd)
repo=$(cd "$hyalo/.." && pwd)

files="/usr/bin/veltrix-hyalo /usr/bin/veltrix-hyalo-session /usr/lib/veltrix-hyalo/restore-wallpaper
/usr/lib/veltrix-hyalo/start-shell /usr/bin/veltrix-shell
/usr/lib/systemd/user/veltrix-rust-shell.service
/usr/share/veltrix/hyalo/hyalo.toml /usr/share/wayland-sessions/veltrix-hyalo.desktop"
# The shell's glass as the token export states it: what Hyalo paints its own glass with (the
# window controls, render/glass_tokens.rs). Without it they fall back to a plain capsule,
# silently. The veltrix package ships it; a dev install has no package, so this puts
# it there — and leaves it alone wherever a package owns it.
tokens=/usr/share/veltrix/settings-data/tokens/glass.json
# No pacman (not Arch) means ownership cannot be proven either way: treat the file as
# owned, so it is never deleted on uninstall or overwritten on install by mistake.
owned() {
    command -v pacman >/dev/null 2>&1 || return 0
    pacman -Qqo "$1" >/dev/null 2>&1
}

if [ "$(id -u)" = 0 ]; then
    echo "Run it as yourself, not as root: it builds in your checkout and asks for sudo itself." >&2
    exit 1
fi

if [ "${1:-}" = "--uninstall" ]; then
    echo "Removing the Hyalo preview session…"
    # shellcheck disable=SC2086
    sudo rm -f $files
    owned "$tokens" || sudo rm -f "$tokens"
    sudo rmdir /usr/lib/veltrix-hyalo /usr/share/veltrix/hyalo 2>/dev/null || true
    echo "Done. Your own ~/.config/veltrix/hyalo*.toml files, if any, are left as they are."
    exit 0
fi

# Preflight: every source the install needs, checked before building anything and long
# before sudo touches /usr. In the standalone repo most of these simply do not exist
# (no toolkit/ shell, no bin/ launcher or unit, no greeter entry, no token export) —
# say so and stop, instead of building for minutes and then half-installing.
# The shipped config lives at config/hyalo/ in the monorepo and in this repo alike
# (standalone: hyalo/config/hyalo/); take whichever is here.
hyalo_toml=$repo/config/hyalo/hyalo.toml
[ -f "$hyalo_toml" ] || hyalo_toml=$hyalo/config/hyalo/hyalo.toml
missing=""
for src in \
    "$repo/bin/veltrix-hyalo-session" \
    "$repo/bin/veltrix-rust-shell.service" \
    "$repo/config/wayland-sessions/veltrix-hyalo.desktop" \
    "$hyalo_toml" \
    "$repo/scripts/export-tokens.mjs" \
    "$repo/toolkit/Cargo.toml" \
    "$hyalo/session/restore-wallpaper" \
    "$hyalo/session/start-shell" \
    "$hyalo/compositor/Cargo.toml"
do
    [ -f "$src" ] || missing="$missing
  $src"
done
if [ -n "$missing" ]; then
    echo "Cannot install the preview session: pieces of it are not in this checkout:" >&2
    echo "$missing" >&2
    echo "The session needs the veltrix monorepo around Hyalo (toolkit/ for the Rust shell," >&2
    echo "bin/ for the session launcher and unit, config/ for the greeter entry, scripts/" >&2
    echo "for the glass-token export). Run this from hyalo/ inside a veltrix checkout." >&2
    echo "Nothing was built or installed. From the standalone Hyalo repo alone:" >&2
    echo "  cargo build --release && ./target/release/veltrix-hyalo --winit" >&2
    exit 1
fi

# It builds THIS checkout: one behind main installs a Hyalo without what main has (2026-10-20:
# a checkout from before #884 installed window controls without the glass).
if git -C "$repo" fetch -q origin main 2>/dev/null \
    && ! git -C "$repo" merge-base --is-ancestor origin/main HEAD; then
    echo "This checkout ($(git -C "$repo" rev-parse --short HEAD)) does not have everything in main"
    echo "($(git -C "$repo" rev-parse --short origin/main)): what you install will lack it."
    if [ -t 0 ]; then
        printf 'Install it anyway? [y/N] '
        read -r answer
        case $answer in y|Y|s|S) ;; *) exit 1 ;; esac
    fi
fi

echo "Building Hyalo (release)…"
(cd "$hyalo" && cargo build --release --locked)
# Hyalo starts the Rust bar, dock and panels together, without a preview key.
echo "Building the Rust shell (release)…"
(cd "$repo/toolkit" && cargo build --release --locked -p veltrix-shell --bin veltrix-shell)

# Still before sudo: both binaries really there, and the glass tokens exported.
for bin in "$hyalo/target/release/veltrix-hyalo" "$repo/toolkit/target/release/veltrix-shell"; do
    [ -x "$bin" ] || { echo "Build did not produce $bin; nothing installed." >&2; exit 1; }
done
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
if owned "$tokens"; then
    echo "The glass tokens come with your veltrix package: left as they are."
else
    echo "Exporting the glass tokens…"
    node --experimental-strip-types "$repo/scripts/export-tokens.mjs" "$tmp/tokens-out" >/dev/null
    [ -f "$tmp/tokens-out/tokens/glass.json" ] \
        || { echo "The token export produced no glass.json; nothing installed." >&2; exit 1; }
fi

# Install with rollback: each destination that already exists is backed up first, and
# any failure puts back what was there (or removes what this run created) instead of
# leaving a half-installed session behind.
installed=""
rollback() {
    echo "Install failed; rolling back what this run changed…" >&2
    for dest in $installed; do
        if [ -e "$tmp/backup$dest" ] || [ -L "$tmp/backup$dest" ]; then
            sudo rm -f "$dest"
            sudo cp -a "$tmp/backup$dest" "$dest" \
                || echo "  could not restore $dest from backup" >&2
        else
            sudo rm -f "$dest" || echo "  could not remove $dest" >&2
        fi
    done
}
install_one() {
    mode=$1 src=$2 dest=$3
    if [ -e "$dest" ] || [ -L "$dest" ]; then
        mkdir -p "$tmp/backup$(dirname "$dest")"
        sudo cp -a "$dest" "$tmp/backup$dest" || { rollback; exit 1; }
    fi
    # Recorded before installing, so even a copy that dies halfway is rolled back.
    installed="$installed $dest"
    sudo install -Dm"$mode" "$src" "$dest" || { rollback; exit 1; }
}

echo "Installing (sudo)…"
sudo -v
install_one 755 "$hyalo/target/release/veltrix-hyalo"              /usr/bin/veltrix-hyalo
install_one 755 "$repo/bin/veltrix-hyalo-session"                  /usr/bin/veltrix-hyalo-session
install_one 755 "$hyalo/session/restore-wallpaper"                 /usr/lib/veltrix-hyalo/restore-wallpaper
install_one 755 "$hyalo/session/start-shell"                       /usr/lib/veltrix-hyalo/start-shell
install_one 755 "$repo/toolkit/target/release/veltrix-shell"       /usr/bin/veltrix-shell
install_one 644 "$repo/bin/veltrix-rust-shell.service"             /usr/lib/systemd/user/veltrix-rust-shell.service
install_one 644 "$hyalo_toml"                                      /usr/share/veltrix/hyalo/hyalo.toml
install_one 644 "$repo/config/wayland-sessions/veltrix-hyalo.desktop" /usr/share/wayland-sessions/veltrix-hyalo.desktop
if ! owned "$tokens"; then
    install_one 644 "$tmp/tokens-out/tokens/glass.json" "$tokens"
fi

# Session daemon and CLI are installed by install.sh, not by this compositor installer.
# They must come from this checkout too: older binaries default to the TS routes.
echo "Run install.sh from this checkout as well to update veltrix-sessiond and veltrix-ipc."

echo
echo "Installed: $(/usr/bin/veltrix-hyalo --version)"
echo "Log out; in the greeter, pick \"Veltrix — Hyalo preview\" under the password field."
echo "Ctrl+Alt+Backspace ends the session. To remove it: $0 --uninstall"
echo "Hyalo starts the Rust shell exclusively from the next login (#1017)."
