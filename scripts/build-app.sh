#!/bin/bash
# Builds dist/Remota.app. Signs ad hoc unless SIGN_IDENTITY names a certificate.
# macOS ties the Screen Recording and Accessibility grants to the signature, so an
# ad-hoc build must be granted again after every rebuild; a certificate keeps them.
set -euo pipefail
cd "$(dirname "$0")/.."

export MACOSX_DEPLOYMENT_TARGET=13.0
# Panic messages name source files; without this they carry the builder's home folder.
separator=$'\x1f'
export CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo${separator}--remap-path-prefix=$PWD=/remota"
cargo build --release -p remota-app

version=$(cargo pkgid -p remota-app | sed 's/.*[#@]//')
app=dist/build/Remota.app
contents=$app/Contents

rm -rf dist/build
mkdir -p "$contents"/{MacOS,Resources,Library/LaunchDaemons}
cp target/release/remota "$contents/MacOS/remota"
cp packaging/Info.plist "$contents/Info.plist"
cp packaging/Remota.icns LICENSE NOTICE.md README.md "$contents/Resources/"
python3 scripts/third-party-licenses.py "$contents/Resources/THIRD_PARTY_LICENSES.md"
cp packaging/app.remota.host.daemon.plist "$contents/Library/LaunchDaemons/"
plutil -replace CFBundleShortVersionString -string "$version" "$contents/Info.plist"
plutil -replace CFBundleVersion -string "$version" "$contents/Info.plist"

identity=${SIGN_IDENTITY:--}
flags=(--force --sign "$identity" --timestamp=none)
if [[ $identity != - ]]; then
    flags+=(--options runtime)
fi
codesign "${flags[@]}" "$app"
codesign --verify --deep --strict "$app"

# Only a finished app replaces the last one.
rm -rf dist/Remota.app
mv "$app" dist/
rmdir dist/build
echo "$PWD/dist/Remota.app"
