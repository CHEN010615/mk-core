#!/usr/bin/env bash
set -euo pipefail

if [[ $# -lt 2 || $# -gt 3 ]]; then
  printf 'Usage: %s VERSION OUTPUT_DIR [fake|real]\n' "$0" >&2
  exit 2
fi
version=$1
variant=${3:-fake}
case "$variant" in
  fake) product=MKCoreFake; features=fake; limit_mb=8; prefix=ios ;;
  real)
    product=MKCore
    prefix=ios-real
    features=real,metal
    limit_mb=20
    export CARGO_PROFILE_RELEASE_OPT_LEVEL=z
    rustlib="$(rustc --print sysroot)/lib"
    objcopy="$rustlib/rustlib/$(rustc -vV | awk '/^host:/ {print $2}')/bin/rust-objcopy"
    ;;
  *) echo 'Expected fake or real' >&2; exit 2 ;;
esac
mkdir -p "$2"
output=$(cd "$2" && pwd)
cd "$(dirname "$0")/.."
repo=$PWD
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

export IPHONEOS_DEPLOYMENT_TARGET=27.0
export CARGO_PROFILE_RELEASE_DEBUG=1 CARGO_PROFILE_RELEASE_STRIP=none
targets=(aarch64-apple-ios aarch64-apple-ios-sim)
rustup target add "${targets[@]}"
for target in "${targets[@]}"; do
  if [[ "$variant" == real ]]; then
    spec=crates/pdf/native/archives.json
    url=$(jq -er --arg t "$target" '.[$t].url' "$spec")
    sha=$(jq -er --arg t "$target" '.[$t].sha256' "$spec")
    MK_PDFIUM_DIR=$(crates/pdf/native/install.sh "$target" "$url" "$sha" "$HOME/.cache/mk-pdfium")
    export MK_PDFIUM_DIR
  fi
  cargo build --locked --release --lib -p mk-api --no-default-features --features "$features" --target "$target"
done
target_dir=${CARGO_TARGET_DIR:-"$repo/target"}

cat > "$work/Probe.swift" <<'SWIFT'
import Foundation

#if LINK_CORE
private final class Adapters: BackgroundScheduler, SourceResolver {
    func requestRun(work: BackgroundWork) throws {}
    func cancel(work: BackgroundWork) throws {}
    func resolveFile(token: String) throws -> FileSource { throw AdapterError.Failure(code: 40400) }
    func resolveFolder(token: String) throws -> FolderSource { throw AdapterError.Failure(code: 40400) }
    func release(token: String) {}
}
#endif

@main struct Probe {
    static func main() async throws {
        #if LINK_CORE
        let data = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: data, withIntermediateDirectories: true)
        let adapters = Adapters()
        let core = try await openCore(
            config: CoreConfig(
                dataDir: data.path, cacheDir: data.appendingPathComponent("cache").path,
                device: DeviceProfile(maxThreads: 1, memoryBudgetMb: 128, embedBatchSize: 4),
                fake: FakeOptions(scenario: "default", speed: 1, persist: false)),
            backgroundScheduler: adapters, sourceResolver: adapters)
        let page = try await core.documents().listDocuments(
            query: DocumentQuery(groupId: nil, nameContains: nil, sort: .nameAsc),
            page: PageRequest(cursor: nil, limit: 10))
        print(coreVersion(), page.items.count)
        try FileManager.default.removeItem(at: data)
        #else
        print("Baseline")
        #endif
    }
}
SWIFT

printf '### iOS %s %s\n\n| 产物 | 字节 |\n| --- | ---: |\n' "$product" "$version" > "$work/${prefix}-sizes.md"
limit_bytes=$((limit_mb * 1024 * 1024))
libraries=()
for target in "${targets[@]}"; do
  case "$target" in
    aarch64-apple-ios) sdk=iphoneos; triple=arm64-apple-ios27.0 ;;
    aarch64-apple-ios-sim) sdk=iphonesimulator; triple=arm64-apple-ios27.0-simulator ;;
  esac
  slice="$work/$target"
  symbol_dir="$work/symbols/$target"
  mkdir -p "$slice" "$symbol_dir"
  archive="$slice/lib${product}.a"
  debug_archive="$symbol_dir/lib${product}.a"
  cp "$target_dir/$target/release/libmkcore.a" "$debug_archive"
  if [[ "$variant" == real ]]; then
    # Apple strip -S corrupts relocation records in the arm64 AWS-LC assembly.
    DYLD_LIBRARY_PATH="$rustlib" "$objcopy" --strip-debug "$debug_archive" "$archive"
  else
    xcrun strip -S -o "$archive" "$debug_archive"
  fi
  libraries+=(-library "$archive")

  sdk_path=$(xcrun --sdk "$sdk" --show-sdk-path)
  flags=(-target "$triple" -sdk "$sdk_path" -swift-version 6 -parse-as-library -Osize -Xlinker -dead_strip)
  xcrun --sdk "$sdk" swiftc "${flags[@]}" "$work/Probe.swift" -o "$slice/baseline"
  wrapper=(-D LINK_CORE -I "$repo/bindings/swift/mkcoreFFI" "$repo/bindings/swift/MKCore/mkcore.swift" "$work/Probe.swift")
  probe_module="$slice/${product}Probe.swiftmodule"
  xcrun --sdk "$sdk" swiftc "${flags[@]}" "${wrapper[@]}" -g -module-name ${product}Probe \
    -whole-module-optimization -emit-object -emit-module -emit-module-path "$probe_module" -o "$slice/probe.o"
  if [[ "$variant" == real ]]; then
    flags+=(-lc++ -framework CoreGraphics -framework CoreFoundation -framework Foundation -framework Metal -framework MetalKit -framework Security -framework SystemConfiguration)
  fi
  xcrun --sdk "$sdk" swiftc "${flags[@]}" "$slice/probe.o" "$archive" -o "$slice/linked"
  if [[ "$variant" == real ]]; then
    # Xcode's release setting for an executable is STRIP_STYLE=all.
    xcrun strip "$slice/baseline" "$slice/linked"
  else
    xcrun strip -S -x "$slice/baseline" "$slice/linked"
  fi
  delta=$(($(stat -f%z "$slice/linked") - $(stat -f%z "$slice/baseline")))
  if (( delta <= 0 || delta > limit_bytes )); then
    printf 'Unexpected linked size for %s: %s bytes (maximum %s)\n' "$target" "$delta" "$limit_bytes" >&2
    exit 1
  fi
  printf '| %s 链接后净增量 | %s |\n' "$target" "$delta" >> "$work/${prefix}-sizes.md"

  # A static archive has no image UUID. Keep its DWARF for consumer dSYMs,
  # and distribute a UUID-matched dSYM for the actual linked probe binary.
  probe="$symbol_dir/${product}Probe"
  xcrun --sdk "$sdk" swiftc "${flags[@]}" "$slice/probe.o" "$debug_archive" \
    -Xlinker -add_ast_path -Xlinker "$probe_module" -o "$probe"
  xcrun dsymutil "$probe" -o "$probe.dSYM"
  binary_uuid=$(xcrun dwarfdump --uuid "$probe" | awk '{ print $2 }')
  dsym_uuid=$(xcrun dwarfdump --uuid "$probe.dSYM" | awk '{ print $2 }')
  [[ -n "$binary_uuid" && "$binary_uuid" == "$dsym_uuid" ]]
  xcrun strip -S -x "$probe"
done

xcodebuild -create-xcframework "${libraries[@]}" -output "$work/${product}.xcframework"
(
  cd "$work"
  zip -q -X -r "$product.xcframework.zip" "$product.xcframework"
  zip -q -X -r "$prefix-debug-symbols.zip" symbols
  archive="$product.xcframework.zip"
  checksum=$(swift package compute-checksum "$archive")
  printf '%s  %s\n' "$checksum" "$archive" > "$archive.sha256"
  for artifact in "$archive" "$prefix-debug-symbols.zip"; do
    printf '| %s | %s |\n' "$artifact" "$(stat -f%z "$artifact")" >> "$prefix-sizes.md"
  done
  mv "$archive" "$archive.sha256" "$prefix-debug-symbols.zip" "$prefix-sizes.md" "$output/"
)
cat "$output/$prefix-sizes.md"
