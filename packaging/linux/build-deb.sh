#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
version="${VERSION:-0.1.1}"
stage="$root/dist/deb-root"
binary="$root/target/release/elevation-finder"

rm -rf "$stage"
mkdir -p \
  "$stage/DEBIAN" \
  "$stage/usr/bin" \
  "$stage/usr/share/applications" \
  "$stage/usr/share/icons/hicolor/512x512/apps" \
  "$stage/usr/share/doc/elevation-finder"

install -m 755 "$binary" "$stage/usr/bin/elevation-finder"
install -m 644 "$root/packaging/linux/elevation-finder.desktop" "$stage/usr/share/applications/elevation-finder.desktop"
install -m 644 "$root/assets/icon.png" "$stage/usr/share/icons/hicolor/512x512/apps/elevation-finder.png"
install -m 644 "$root/README.md" "$stage/usr/share/doc/elevation-finder/README.md"

mkdir -p "$stage/debian/elevation-finder/DEBIAN"
cat > "$stage/debian/control" <<EOF
Source: elevation-finder

Package: elevation-finder
Architecture: amd64
EOF
install -m 755 "$binary" "$stage/debian/elevation-finder/elevation-finder"
linked_depends="$(
  cd "$stage"
  dpkg-shlibdeps -O -e debian/elevation-finder/elevation-finder | sed 's/^shlibs:Depends=//'
)"
rm -rf "$stage/debian"
# OpenGL and the window libraries are opened at runtime, so dpkg-shlibdeps
# does not see them. libc6 comes from the linked libraries.
depends="${linked_depends}, libgl1, libx11-6, libxcursor1, libxi6, libxrandr2, libxkbcommon0, libwayland-client0"

cat > "$stage/DEBIAN/control" <<EOF
Package: elevation-finder
Version: ${version}
Section: science
Priority: optional
Architecture: amd64
Depends: ${depends}
Maintainer: Elevation Finder
Description: Desktop 3D terrain viewer with elevation highlighting and place search
EOF

mkdir -p "$root/dist"
dpkg-deb --build "$stage" "$root/dist/ElevationFinder_${version}_amd64.deb"
