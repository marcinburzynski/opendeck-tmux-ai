#!/usr/bin/env bash
# Build the plugin and copy it to OpenDeck's plugin directory.
set -euo pipefail
cd "$(dirname "$0")"
plugin=me.burza.tmuxdeck.sdPlugin
target="${XDG_CONFIG_HOME:-$HOME/.config}/opendeck/plugins/$plugin"

cargo build --release
mkdir -p "$target/bin"
cp -r "$plugin/manifest.json" "$plugin/icons" "$target/"
# Replace instead of overwrite: the old binary may be running.
install -m 755 target/release/tmuxdeck "$target/bin/tmuxdeck.new"
mv "$target/bin/tmuxdeck.new" "$target/bin/tmuxdeck"
echo "Installed to $target. Restart OpenDeck to load it."
