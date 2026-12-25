#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SVG="$ROOT/assets/carumcarvi.svg"
OUT="$ROOT/assets"

cp "$SVG" "$ROOT/site/favicon.svg"

# Raster PNG sizes
for size in 16 32 64 128 256 512 1024; do
  rsvg-convert -w "$size" -h "$size" "$SVG" -o "$OUT/carumcarvi-${size}.png"
done

# macOS .icns via iconutil (if available)
if command -v iconutil >/dev/null 2>&1; then
  ICONSET="$OUT/CarumCarvi.iconset"
  rm -rf "$ICONSET"
  mkdir -p "$ICONSET"
  for s in 16 32 128 256 512; do
    cp "$OUT/carumcarvi-${s}.png" "$ICONSET/icon_${s}x${s}.png"
    s2=$((s * 2))
    cp "$OUT/carumcarvi-${s2}.png" "$ICONSET/icon_${s}x${s}@2x.png"
  done
  iconutil -c icns "$ICONSET" -o "$OUT/CarumCarvi.icns"
  rm -rf "$ICONSET"
fi

# Windows .ico (PNG-in-ICO, standard since Windows Vista)
python3 - "$OUT" <<'PY'
import struct, sys, pathlib
out = pathlib.Path(sys.argv[1])
sizes = [16, 32, 64, 128, 256]
blobs = [(s, (out / f"carumcarvi-{s}.png").read_bytes()) for s in sizes]
header = struct.pack("<HHH", 0, 1, len(blobs))
offset = 6 + 16 * len(blobs)
entries = []
for s, data in blobs:
    dim = 0 if s >= 256 else s
    entries.append(struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(data), offset))
    offset += len(data)
(out / "carumcarvi.ico").write_bytes(header + b"".join(entries) + b"".join(d for _, d in blobs))
PY

echo "Icons generated in $OUT"
