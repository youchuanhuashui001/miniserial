#!/bin/sh
set -eu

if [ "$#" -ne 3 ]; then
    printf 'Usage: %s BINARY VERSION OUTPUT_DIRECTORY\n' "$0" >&2
    exit 2
fi

binary=$1
version=$2
project_dir=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
dpkg --validate-version "$version"
arch=$(dpkg --print-architecture)
mkdir -p -- "$3"
output=$(CDPATH='' cd -- "$3" && pwd)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

install -D -m 755 -- "$binary" "$work/package/usr/bin/miniserial"
strip --strip-unneeded "$work/package/usr/bin/miniserial"
install -D -m 644 -- "$project_dir/data/io.github.miniserial.desktop" \
    "$work/package/usr/share/applications/io.github.miniserial.desktop"
install -D -m 644 -- "$project_dir/data/io.github.miniserial.png" \
    "$work/package/usr/share/icons/hicolor/128x128/apps/io.github.miniserial.png"

mkdir -p "$work/debian" "$work/package/DEBIAN"
cd "$work"
cat > debian/control <<'CONTROL'
Source: miniserial
Maintainer: Miniserial Contributors
Section: utils
Priority: optional

Package: miniserial
Architecture: any
Description: Native serial workbench for Linux
CONTROL

shlibs=$(dpkg-shlibdeps -O -epackage/usr/bin/miniserial)
depends=${shlibs#shlibs:Depends=}
if [ "$depends" = "$shlibs" ] || [ -z "$depends" ]; then
    printf '%s\n' 'Could not determine runtime dependencies.' >&2
    exit 1
fi

cat > package/DEBIAN/control <<CONTROL
Package: miniserial
Version: $version
Architecture: $arch
Maintainer: Miniserial Contributors
Section: utils
Priority: optional
Installed-Size: $(du -sk package/usr | cut -f 1)
Depends: $depends
Description: Native serial workbench for Linux
 GTK 3 and VTE serial terminal with command shortcuts and JSON Lines logging.
CONTROL

dpkg-deb --root-owner-group --build package "$output/miniserial_${version}_${arch}.deb"
