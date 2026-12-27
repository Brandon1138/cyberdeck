#!/bin/bash
# Run from any directory. The CLI's package install already locks esbuild via tsx.
set -euo pipefail
cd "$(dirname "$0")/.."
node_bin="${NODE:-$(command -v node)}"
"$node_bin" -e 'if (process.versions.node.split(".")[0] !== "24") throw Error("Use Node 24, as for the Cyberdeck CLI")'
esbuild="$("$node_bin" -p 'require.resolve("esbuild/bin/esbuild", {paths:[require.resolve("tsx")]})')"
target="desktop/target"
out="$target"
profile=debug
args=(--locked -j 2)
usage() { echo "Usage: $0 [--release|--visual-test] [--offline]" >&2; exit 2; }
for arg in "$@"; do
  case "$arg" in
    --offline) args+=(--offline) ;;
    --release)
      [[ "$out" == "$target" && "$profile" == debug ]] || usage
      profile=release
      args+=(--release) ;;
    --visual-test)
      [[ "$out" == "$target" && "$profile" == debug ]] || usage
      out="$target/test"
      args+=(--features visual-test) ;;
    *) usage ;;
  esac
done
mkdir -p "$out"
"$esbuild" desktop/adapter.mjs --platform=node --format=esm --bundle --outfile="$out/adapter.mjs"
cargo +1.100.0 build --manifest-path desktop/Cargo.toml "${args[@]}"
bundle="$out/Cyberdeck Desktop.app/Contents"
mkdir -p "$bundle/MacOS" "$bundle/Resources"
cp -X desktop/Info.plist "$bundle/Info.plist"
if [[ "$out" != "$target" ]]; then
  plutil -replace CFBundleIdentifier -string com.brandon1138.cyberdeck.desktop.test "$bundle/Info.plist"
fi
cp -X "$target/$profile/cyberdeck-desktop" "$bundle/MacOS/cyberdeck-desktop"
cp -X "$out/adapter.mjs" LICENSE NOTICE desktop/LICENSE-LUCIDE "$bundle/Resources/"
cp -X "$node_bin" "$bundle/Resources/node"
node_license="$(dirname "$node_bin")/../LICENSE"
if [[ -f "$node_license" ]]; then cp -X "$node_license" "$bundle/Resources/Node-LICENSE"; fi
source_icon=src/client/assets/cyberpunk-prompt.png
icon_key="$(shasum -a 256 "$source_icon" | cut -d ' ' -f1)"
icon="$target/Cyberdeck-$icon_key.icns"
if [[ ! -s "$icon" ]]; then
  icons="$target/Cyberdeck.iconset"
  mkdir -p "$icons"
  for n in 16 32 128 256 512; do
    for scale in 1 2; do
      suffix=""
      if [[ $scale = 2 ]]; then suffix="@2x"; fi
      sips -z "$((n*scale))" "$((n*scale))" "$source_icon" --out "$icons/icon_${n}x${n}${suffix}.png" >/dev/null
    done
  done
  iconutil -c icns "$icons" -o "$icons.icns"
  mv "$icons.icns" "$icon"
fi
cp -X "$icon" "$bundle/Resources/Cyberdeck.icns"
codesign --force --sign - "$bundle/Resources/node"
# Finder can tag a previously built app in Documents. codesign refuses
# FinderInfo even on the generated bundle directory. Leave other attributes alone.
if xattr -p com.apple.FinderInfo "$out/Cyberdeck Desktop.app" >/dev/null 2>&1; then
  xattr -d com.apple.FinderInfo "$out/Cyberdeck Desktop.app"
fi
codesign --force --sign - "$out/Cyberdeck Desktop.app"
codesign --verify --deep --strict "$out/Cyberdeck Desktop.app"
echo "$PWD/$out/Cyberdeck Desktop.app"
