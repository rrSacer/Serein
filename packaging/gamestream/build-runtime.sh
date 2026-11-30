#!/usr/bin/env bash
# Run by GitHub Actions, from the repository root. No local source compilation is needed.
set -euo pipefail
cmake -S native/gamestream -B target/moonlight -G Ninja -DCMAKE_BUILD_TYPE=Release
cmake --build target/moonlight --parallel 2
ctest --test-dir target/moonlight --output-on-failure
curl -fL --retry 2 'https://github.com/SunshineStream/Sunshine/releases/download/v2026.914.233613/Sunshine_2026.914.233613_x86_64.AppImage' -o target/sunshine.AppImage
printf '%s  %s\n' '6f80297a853bcf8cda114ff131b5c0a8c9a4d96a2a9c3dee1f04c39c54206846' 'target/sunshine.AppImage' | sha256sum -c -
chmod +x target/sunshine.AppImage
# Cargo's CI cache can restore this tree with the native executables filtered out.
# Rebuild it from the verified AppImage so extraction never nests in a stale copy.
rm -rf -- target/gamestream-runtime
mkdir -p target/gamestream-runtime
(cd target/gamestream-runtime && ../sunshine.AppImage --appimage-extract >/dev/null)
mv -T target/gamestream-runtime/squashfs-root target/gamestream-runtime/sunshine
test -x target/gamestream-runtime/sunshine/usr/bin/sunshine
python3 packaging/gamestream/bundle.py target/moonlight/serein-moonlight target/gamestream-runtime
mkdir -p target/gamestream-runtime/moonlight/probes
# These tiny generated 720p keyframes probe the actual decoder/device/profile.
# They contain no captured user content and do not require a GPU to produce.
ffmpeg -v error -y -f lavfi -i color=c=black:size=1280x720:rate=60 -frames:v 1 -c:v libx265 -preset ultrafast -tune zerolatency -x265-params 'log-level=error:keyint=1:bframes=0:pools=1' -f hevc target/gamestream-runtime/moonlight/probes/hevc.bin
ffmpeg -v error -y -f lavfi -i color=c=black:size=1280x720:rate=60 -frames:v 1 -c:v libaom-av1 -usage realtime -cpu-used 8 -lag-in-frames 0 -g 1 -f obu target/gamestream-runtime/moonlight/probes/av1.bin
mkdir -p target/gamestream-runtime/source
cp -a native/gamestream target/gamestream-runtime/source/adapter
for source in moonlight-src embedded-src; do
  tar --exclude='.git' -czf "target/gamestream-runtime/source/$source.tar.gz" -C target/moonlight/_deps "$source"
done
