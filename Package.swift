// swift-tools-version: 6.0
import PackageDescription

// 发布流水线在打 tag 前写入下载地址和校验和。本地可把 release ZIP 解压到 dist 后构建。
let fakeBinary = Target.binaryTarget(name: "MKCoreFakeNative", url: "https://github.com/CHEN010615/mk-core/releases/download/v0.1.0-rc.1/MKCoreFake.xcframework.zip", checksum: "9549eed03ce74396fc60e9872958ea4d9fe381593242ef678c6af7f2c1e04a54")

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
