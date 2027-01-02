#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) Opinsys Oy 2026

set -euo pipefail

source scripts/project-version.sh
source scripts/runtime.sh

platform=${1:?expected linux-arm64 or linux-x64}
read -r runtime_arch runtime_size runtime_sha < <(runtime_info "$platform")
version=$(read_project_version Cargo.toml)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
app=$work/AppDir
bin=$app/usr/bin/puu-install
licenses=$app/usr/share/licenses/puu-install
image=$work/puu-install-$version-$platform.AppImage
url=https://github.com/AppImage/type2-runtime/releases/download/20251108

curl -fsSL --retry 3 "$url/runtime-$runtime_arch" -o "$work/runtime"
printf '%s  %s\n' "$runtime_sha" "$work/runtime" | sha256sum -c -
[[ $(stat -c %s "$work/runtime") == "$runtime_size" ]]

OPENSSL_STATIC=0 cargo rustc --locked --release --target-dir "$work/target" -- \
  -C link-arg=-Wl,--push-state,--no-as-needed,-lssl,-lcrypto,--pop-state \
  -C link-arg=-Wl,-rpath,\$ORIGIN/../lib

install -Dm755 "$work/target/release/puu-install" "$bin"
install -m755 appimage/AppRun "$app/"
install -m644 appimage/puu-install.{desktop,png} "$app/"
ln -s puu-install.png "$app/.DirIcon"
mkdir -p "$licenses" "$app/usr/share/puu-install"
printf '{}\n' > "$app/usr/share/puu-install/config.yaml"
install -m644 LICENSE appimage/runtime.LICENSE /usr/share/common-licenses/Apache-2.0 "$licenses/"
for package in libssl3 libgcc-s1; do
  install -m644 "/usr/share/doc/$package/copyright" "$licenses/$package.copyright"
done

needed=$(readelf -d "$bin" | awk '/\(NEEDED\)/ {print $NF}')
libraries=(libcrypto.so.3 libssl.so.3 libgcc_s.so.1)
for lib in "${libraries[@]}"; do
  grep -Fxq "[$lib]" <<< "$needed" || { echo "Missing DT_NEEDED: $lib" >&2; exit 1; }
  install -Dm644 "$(cc -print-file-name="$lib")" "$app/usr/lib/$lib"
done

mksquashfs "$app" "$work/root.squashfs" -noappend -all-root -no-progress
cat "$work/runtime" "$work/root.squashfs" > "$image"
chmod 755 "$image"
cd "$work"
unsquashfs -no-progress -offset "$runtime_size" "$image" >/dev/null
links=$(ldd "$work/squashfs-root/usr/bin/puu-install")
for lib in "${libraries[@]}"; do
  grep -Fq "$lib => $work/squashfs-root/usr/bin/../lib/$lib " <<< "$links" || {
    echo "Expected bundled $lib: $links" >&2
    exit 1
  }
done
if [[ ${PUU_ROSETTA:-0} == 1 ]]; then
  # Rosetta rejects the AppImage magic in the runtime's ELF header.
  echo 'Rosetta: testing AppRun from the extracted image'
  actual=$(./squashfs-root/AppRun --version)
else
  actual=$("$image" --appimage-extract-and-run --version)
fi
[[ "$actual" == "puu-install $version" ]]
install -m755 "$image" /out/
