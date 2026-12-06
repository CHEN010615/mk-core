#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 ]]; then
  printf 'Usage: %s VERSION OUTPUT_DIR\n' "$0" >&2
  exit 2
fi
version=$1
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
  cargo build --locked --release --lib -p mk-api --features fake --target "$target"
done
target_dir=${CARGO_TARGET_DIR:-"$repo/target"}

cat > "$work/Probe.swift" <<'SWIFT'
import Foundation

#if LINK_CORE
private final class Adapters: SecretStore, BackgroundScheduler, SourceResolver {
    func get(key: String) throws -> String? { nil }
    func set(key: String, value: String) throws {}
    func delete(key: String) throws {}
    func listKeys() throws -> [String] { [] }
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
            secretStore: adapters, backgroundScheduler: adapters, sourceResolver: adapters)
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

printf '### iOS %s\n\n| 产物 | 字节 |\n| --- | ---: |\n' "$version" > "$work/ios-sizes.md"
limit_bytes=$((8 * 1024 * 1024))
libraries=()
for target in "${targets[@]}"; do
  case "$target" in
    aarch64-apple-ios) sdk=iphoneos; triple=arm64-apple-ios27.0 ;;
    aarch64-apple-ios-sim) sdk=iphonesimulator; triple=arm64-apple-ios27.0-simulator ;;
  esac
  slice="$work/$target"
  symbol_dir="$work/symbols/$target"
  mkdir -p "$slice" "$symbol_dir"
  archive="$slice/libMKCoreFake.a"
  debug_archive="$symbol_dir/libMKCoreFake.a"
  cp "$target_dir/$target/release/libmkcore.a" "$debug_archive"
  xcrun strip -S -o "$archive" "$debug_archive"
  libraries+=(-library "$archive")

  sdk_path=$(xcrun --sdk "$sdk" --show-sdk-path)
  flags=(-target "$triple" -sdk "$sdk_path" -swift-version 6 -parse-as-library -Osize -Xlinker -dead_strip)
  xcrun --sdk "$sdk" swiftc "${flags[@]}" "$work/Probe.swift" -o "$slice/baseline"
  wrapper=(-D LINK_CORE -I "$repo/bindings/swift/mkcoreFFI" "$repo/bindings/swift/MKCore/mkcore.swift" "$work/Probe.swift")
  probe_module="$slice/MKCoreFakeProbe.swiftmodule"
  xcrun --sdk "$sdk" swiftc "${flags[@]}" "${wrapper[@]}" -g -module-name MKCoreFakeProbe \
    -whole-module-optimization -emit-object -emit-module -emit-module-path "$probe_module" -o "$slice/probe.o"
  xcrun --sdk "$sdk" swiftc "${flags[@]}" "$slice/probe.o" "$archive" -o "$slice/linked"
  xcrun strip -S -x "$slice/baseline" "$slice/linked"
  delta=$(($(stat -f%z "$slice/linked") - $(stat -f%z "$slice/baseline")))
  if (( delta <= 0 || delta > limit_bytes )); then
    printf 'Unexpected linked size for %s: %s bytes (maximum %s)\n' "$target" "$delta" "$limit_bytes" >&2
    exit 1
  fi
  printf '| %s 链接后净增量 | %s |\n' "$target" "$delta" >> "$work/ios-sizes.md"

  # A static archive has no image UUID. Keep its DWARF for consumer dSYMs,
  # and distribute a UUID-matched dSYM for the actual linked probe binary.
  probe="$symbol_dir/MKCoreFakeProbe"
  xcrun --sdk "$sdk" swiftc "${flags[@]}" "$slice/probe.o" "$debug_archive" \
    -Xlinker -add_ast_path -Xlinker "$probe_module" -o "$probe"
  xcrun dsymutil "$probe" -o "$probe.dSYM"
  binary_uuid=$(xcrun dwarfdump --uuid "$probe" | awk '{ print $2 }')
  dsym_uuid=$(xcrun dwarfdump --uuid "$probe.dSYM" | awk '{ print $2 }')
  [[ -n "$binary_uuid" && "$binary_uuid" == "$dsym_uuid" ]]
  xcrun strip -S -x "$probe"
done

xcodebuild -create-xcframework "${libraries[@]}" -output "$work/MKCoreFake.xcframework"
(
  cd "$work"
  zip -q -X -r MKCoreFake.xcframework.zip MKCoreFake.xcframework
  zip -q -X -r ios-debug-symbols.zip symbols
  checksum=$(swift package compute-checksum MKCoreFake.xcframework.zip)
  printf '%s  %s\n' "$checksum" MKCoreFake.xcframework.zip > MKCoreFake.xcframework.zip.sha256
  for artifact in MKCoreFake.xcframework.zip ios-debug-symbols.zip; do
    printf '| %s | %s |\n' "$artifact" "$(stat -f%z "$artifact")" >> ios-sizes.md
  done
)
mv "$work"/{MKCoreFake.xcframework.zip,MKCoreFake.xcframework.zip.sha256,ios-debug-symbols.zip,ios-sizes.md} "$output/"
cat "$output/ios-sizes.md"
