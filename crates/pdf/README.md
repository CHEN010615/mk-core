# mk-pdf

`PdfiumExtractor` 接收 `mk_ports::ByteSource`，按页提取原始 PDF 用户空间的几何和文字。构建使用 PDFium `chromium/8193`（160.0.8193.0，`ae33e57aff13857a4dd73b4bf59d399ab6d51da7`）和随库的继承页框补丁。

## 构建或安装静态库

在有 Git、Python、Ninja 和构建工具链的宿主机上，从仓库根目录运行：

```sh
pdf_work="$(mktemp -d)"
crates/pdf/native/build.sh "$(rustc -vV | sed -n 's/^host: //p')" "$pdf_work"
export MK_PDFIUM_DIR="$pdf_work/artifact/$(rustc -vV | sed -n 's/^host: //p')"
cargo test --locked -p mk-pdf
```

Apple Silicon macOS 支持 `aarch64-apple-darwin`（宿主测试）、`aarch64-apple-ios` 和 `aarch64-apple-ios-sim`，需 Xcode 27.1 和对应 SDK。x86_64 Linux 支持 `x86_64-unknown-linux-gnu`、`aarch64-linux-android` 和 `x86_64-linux-android`，需 C/C++ 工具链和 pkg-config。各目标需要各自的构建目录。iOS 真机和模拟器可依次复用同一个 iOS 构建目录。绑定生成需要 bindgen 0.73.2 所支持的 libclang 版本，必要时设置 `LIBCLANG_PATH` 指向 Xcode toolchain 的 `usr/lib` 或 Linux 的 libclang 目录。

Linux GNU 构建保留 Chromium 的 Debian Bullseye sysroot。构建脚本应用 Unicode 表兼容补丁，用推导长度的常量数组避开该 sysroot 的 libstdc++ 对 65,536 项 `std::to_array` 的编译错误，保留表内容和长度检查。

每个构建目录的 `artifact/` 产生目标目录、同名 `pdfium-<target>.tgz` 和 SHA-256。目标目录含 `include/`、`lib/libpdfium.a`、源码提交、完整 GN 参数、工具版本和许可清单。`build.sh` 锁定源码、depot_tools 与依赖清单，下载阶段校验上游打包脚本的 SHA-256。原生构建显式关闭需要 Chromium Rust 的字体和图像功能，依赖配置只省去该 Rust 工具链。发布时将 `LICENSE` 和 `licenses/` 一并附给下游，确认 C++ 运行时归属，并比对 `dependencies.txt` 和最终链接归档。

可以把发布的静态归档装进本机缓存。消费方将自己的发布清单中的 HTTPS 地址和 SHA-256 作为参数：

```sh
export MK_PDFIUM_DIR="$(crates/pdf/native/install.sh "$pdf_target" "$pdf_archive_url" "$pdf_archive_sha256" "$pdf_cache")"
```

上游 bblanchon 同编号发布包均为动态库。用源码脚本生成的静态归档，或从项目核验的发布清单安装。Cargo 的 `build.rs` 用 `MK_PDFIUM_DIR` 指定的头和静态库，全程无需下载文件。 [PDFium 源码](https://pdfium.googlesource.com/pdfium/+/ae33e57aff13857a4dd73b4bf59d399ab6d51da7) · [上游发布说明](https://github.com/bblanchon/pdfium-binaries/blob/02feff9f75486f5caac18147db45087b6ffbbec6/README.md#static-builds)

iOS 每个 Rust target 分别使用对应的归档，设置 `IPHONEOS_DEPLOYMENT_TARGET=27.0`，构建时链接系统 libc++、CoreGraphics、CoreFoundation。Android 用 NDK r28c、cargo-ndk 4.1.2 和 API 34 交叉链接，并在最终 `libmkcore.so` 检查依赖和 16 KiB 的 LOAD 对齐。

`pdf.yml` 按目标和 `native/` 源码哈希缓存 `artifact/`。命中时省去源码构建，每次都按 SHA-256 校验压缩包并解压后链接。Android 任务还用相同导出和 release 配置分别链接 `FakePdfExtractor` 与 `PdfiumExtractor`，对两份 `.so` 执行 `llvm-strip --strip-all` 并输出字节差。探针检查 PDFium 静态符号、动态依赖和 16 KiB LOAD 对齐，正式 core 的产物尺寸在 B3f 测量。

## 测试夹具

在仓库根目录执行 `python3 crates/pdf/tests/fixtures/generate.py`，用标准库重生成各 PDF。夹具包含合成内嵌字形、英文、含代理对和 ToUnicode 多标量映射的中文、分栏、裁剪外文字、继承/显式框、旋转及两种密码行为。`text.golden`、`layout.golden` 保存文字、Unicode 标量偏移及保留到 0.01 pt 的完整字形框基准。使用锁定的原生归档运行 `cargo test --locked -p mk-pdf` 对比基准。
