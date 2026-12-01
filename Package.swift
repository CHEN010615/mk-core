// swift-tools-version: 6.0
import PackageDescription

// 发布流水线在打 tag 前写入下载地址和校验和。本地可把 release ZIP 解压到 dist 后构建。
let fakeBinary = Target.binaryTarget(name: "MKCoreFakeNative", path: "dist/MKCoreFake.xcframework")

let package = Package(
    name: "MKCore",
    platforms: [.iOS("27.0")],
    products: [.library(name: "MKCoreFake", targets: ["MKCore", "MKCoreFakeNative"])],
    targets: [
        .target(name: "MKCore", dependencies: ["mkcoreFFI"], path: "bindings/swift/MKCore"),
        .systemLibrary(name: "mkcoreFFI", path: "bindings/swift/mkcoreFFI"),
        fakeBinary,
    ]
)
