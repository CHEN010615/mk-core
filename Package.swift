// swift-tools-version: 6.0
import PackageDescription

// 发布流水线在打 tag 前写入下载地址和校验和。本地可把 release ZIP 解压到 dist 后构建。
let fakeBinary = Target.binaryTarget(name: "MKCoreFakeNative", url: "https://github.com/CHEN010615/mk-core/releases/download/v0.2.0-rc.2/MKCoreFake.xcframework.zip", checksum: "39f2ea91a877699a013b9320d50da9afeddc5cfdfa4b1c184c10a7d4bcedc831")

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
