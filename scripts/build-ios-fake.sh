#!/usr/bin/env bash
# 构建 Fake 版 mk-core 的 iOS 产物：MKCoreFake.xcframework + Swift 绑定
set -euo pipefail
cd "$(dirname "$0")/.."
. "$HOME/.cargo/env"

OUT=dist
rm -rf "$OUT/MKCoreFake.xcframework" "$OUT/swift" "$OUT/headers"
mkdir -p "$OUT/swift" "$OUT/headers"

export IPHONEOS_DEPLOYMENT_TARGET=27.0

rustup target add aarch64-apple-ios aarch64-apple-ios-sim

for T in aarch64-apple-ios aarch64-apple-ios-sim; do
  cargo build --release -p mk-api --target "$T" --features fake
done

# 绑定：从宿主机的调试库读取接口元数据
cargo build -p mk-api
cargo run -q -p uniffi-bindgen -- generate \
  --library target/debug/libmkcore.dylib --language swift --out-dir "$OUT/swift"

cp "$OUT/swift/mkcoreFFI.h" "$OUT/headers/"
cp "$OUT/swift/mkcoreFFI.modulemap" "$OUT/headers/module.modulemap"

xcodebuild -create-xcframework \
  -library target/aarch64-apple-ios/release/libmkcore.a -headers "$OUT/headers" \
  -library target/aarch64-apple-ios-sim/release/libmkcore.a -headers "$OUT/headers" \
  -output "$OUT/MKCoreFake.xcframework"

echo "--- sizes ---"
du -sh "$OUT/MKCoreFake.xcframework"
ls -l target/aarch64-apple-ios/release/libmkcore.a target/aarch64-apple-ios-sim/release/libmkcore.a
