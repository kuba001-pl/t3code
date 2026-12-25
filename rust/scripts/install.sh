#!/bin/sh
# Installs T3 Code for this user from the folder of a release, or takes it out of the application
# menu again with --remove, which leaves the T3 home and its threads alone.
set -eu

release=$(cd "$(dirname "$0")" && pwd)
home=${T3CODE_HOME:-$HOME/.t3}
data=${XDG_DATA_HOME:-$HOME/.local/share}
entry=$data/applications/t3code.desktop

if [ "${1:-}" = --remove ]; then
  "$home/runtime/app/t3" __app-release command "$home" uninstall >/dev/null 2>&1 || true
  rm -f "$entry" "$data"/icons/hicolor/*/apps/t3code.png "$home/runtime/app" "$home/runtime/app-previous"
  echo "T3 Code is no longer in the application menu."
  exit
fi

"$release/t3" __app-release adopt "$home"

mkdir -p "$data/applications"
# Quoted for the entry's Exec line, where these characters are special.
program=$(printf '%s' "$home/runtime/app/t3-desktop" | sed 's/[\\"`$]/\\\\&/g; s/%/%%/g')
while IFS= read -r line; do
  case $line in
    Exec=*) printf 'Exec="%s" %%U\n' "$program" ;;
    *) printf '%s\n' "$line" ;;
  esac
done <"$release/share/applications/t3code.desktop" >"$entry"
for icon in "$release"/share/icons/hicolor/*/apps/t3code.png; do
  place=$data/icons/${icon#"$release/share/icons/"}
  mkdir -p "$(dirname "$place")"
  cp "$icon" "$place"
done
echo "T3 Code is in the application menu."
