#!/usr/bin/env bash
# Places the built web client in client/ next to a t3 binary, laid out as Node's release archive
# ships it (scripts/build-cli-archive.ts): the web app's dist, branded, without source maps.
#
#   stage-client.sh [--build] [--from <web dist>] [--brand production|nightly|development] [<dir holding t3>]
#
# --build runs the web app's own build first, which needs the workspace installed (`vp i`).
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
dist="$root/apps/web/dist"
target="$root/rust/target/release"
brand=production
build=false

usage() {
  sed -n '2,7s/^# \{0,1\}//p' "${BASH_SOURCE[0]}" >&2
  exit 64
}

while [ $# -gt 0 ]; do
  case "$1" in
    --build) build=true ;;
    --from) dist="${2:?--from needs a directory}"; shift ;;
    --brand) brand="${2:?--brand needs a name}"; shift ;;
    -*) usage ;;
    *) target="$1" ;;
  esac
  shift
done

case "$brand" in
  production) icons="$root/assets/prod/t3-black-web" ;;
  nightly) icons="$root/assets/nightly/nightly-web" ;;
  development) icons="$root/assets/dev/blueprint-web" ;;
  *) usage ;;
esac

if $build; then
  # A client with a server's address baked in loads for nobody else.
  (cd "$root/apps/web" && env -u VITE_HTTP_URL -u VITE_WS_URL node --run build)
fi

[ -f "$dist/index.html" ] || {
  echo "stage-client.sh: no web build at $dist (run with --build, or name one with --from)" >&2
  exit 1
}
[ -f "$target/t3" ] || {
  echo "stage-client.sh: no t3 binary in $target" >&2
  exit 1
}

staged="$(mktemp -d "$target/.client.XXXXXX")"
trap 'rm -rf "$staged"' EXIT
chmod 755 "$staged"
cp -R "$dist/." "$staged/"
find "$staged" -name '*.map' -type f -delete

# scripts/lib/brand-assets.ts, `WEB_ICON_TARGET_FILENAMES`.
cp "$icons-favicon.ico" "$staged/favicon.ico"
cp "$icons-favicon-16x16.png" "$staged/favicon-16x16.png"
cp "$icons-favicon-32x32.png" "$staged/favicon-32x32.png"
cp "$icons-apple-touch-180.png" "$staged/apple-touch-icon.png"
cp "$icons-icon-192x192.png" "$staged/icon-192x192.png"
cp "$icons-icon-512x512.png" "$staged/icon-512x512.png"

rm -rf "$target/client"
mv "$staged" "$target/client"
trap - EXIT
echo "stage-client.sh: $brand client in $target/client ($(du -sh "$target/client" | cut -f1))"
