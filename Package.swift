// swift-tools-version: 6.0
import Foundation
import PackageDescription

// 发布流水线在打 tag 前写入下载地址和校验和。本地可把 release ZIP 解压到 dist 后构建。
let fakeBinary = Target.binaryTarget(name: "MKCoreFakeNative", url: "https://github.com/CHEN010615/mk-core/releases/download/v0.3.0/MKCoreFake.xcframework.zip", checksum: "128cd8b00f4c1b5111683516a531f3c6c2db3dc497a2cad544002814da8a4cdf")
let realBinary = Target.binaryTarget(name: "MKCoreNative", url: "https://github.com/CHEN010615/mk-core/releases/download/v0.3.0/MKCore.xcframework.zip", checksum: "2437950d051e4fceef537b57e3d9e487858001af702774b4308dddc31efa5dba")

// 发布包提供两个产品。本地允许只构建其中一个。
let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
let hasReal = realBinary.url != nil || FileManager.default.fileExists(atPath: root.appendingPathComponent("dist/MKCore.xcframework").path)
let nativeLinks: [LinkerSetting] = [
    .linkedLibrary("c++"), .linkedFramework("CoreGraphics"), .linkedFramework("CoreFoundation"),
    .linkedFramework("Foundation"), .linkedFramework("Metal"), .linkedFramework("MetalKit"),
    .linkedFramework("Security"), .linkedFramework("SystemConfiguration"),
]

let package = Package(
    name: "MKCore",
    platforms: [.iOS("27.0")],
    targets: [
        .target(name: "MKCore", dependencies: ["mkcoreFFI"], path: "bindings/swift/MKCore",
                linkerSettings: hasReal ? nativeLinks : []),
        .systemLibrary(name: "mkcoreFFI", path: "bindings/swift/mkcoreFFI"),
    ]
)

if !hasReal || fakeBinary.url != nil || FileManager.default.fileExists(atPath: root.appendingPathComponent("dist/MKCoreFake.xcframework").path) {
    package.targets.append(fakeBinary)
    package.products.append(.library(name: "MKCoreFake", targets: ["MKCore", "MKCoreFakeNative"]))
}
if hasReal {
    package.targets.append(realBinary)
    package.products.append(.library(name: "MKCore", targets: ["MKCore", "MKCoreNative"]))
}
