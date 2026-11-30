#!/usr/bin/env bash
# Build satty-pin in release mode and install it for the current user.
# Non-interactive, no sudo, and nothing outside $BINDIR / $LICENSEDIR is touched.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BINDIR="${XDG_BIN_HOME:-$HOME/.local/bin}"
DEST="$BINDIR/satty-pin"
LICENSEDIR="${XDG_DATA_HOME:-$HOME/.local/share}/licenses/satty-pin"

cd "$REPO_ROOT"
cargo build --release --locked

# Refuse to clobber a file that is not a satty-pin install (e.g. another tool
# that happens to be named satty-pin). Never follow an existing symlink.
if [ -L "$DEST" ]; then
    echo "refusing to overwrite symlink $DEST" >&2
    exit 1
fi
if [ -e "$DEST" ] && ! grep -qa "satty-pin" "$DEST" 2>/dev/null; then
    echo "refusing to overwrite $DEST: not a satty-pin binary" >&2
    exit 1
fi

install -Dm755 target/release/satty-pin "$DEST"

# Keep the license and its copyright notice with the installed program.
install -Dm644 LICENSE "$LICENSEDIR/LICENSE"

echo "installed $DEST"
