# mk-pdf

`PdfiumExtractor` 接收 `mk_ports::ByteSource`，按页提取原始 PDF 用户空间的几何和文字。构建使用 PDFium `chromium/8193`（160.0.8193.0，`ae33e57aff13857a4dd73b4bf59d399ab6d51da7`）和随库的继承页框补丁。

## 安装静态库

日常开发和 CI 从 `crates/pdf/native/archives.json` 读取目标的下载地址与 SHA-256。使用 `jq` 从仓库根目录安装宿主机归档并运行测试：

```sh
pdf_target="$(rustc -vV | sed -n 's/^host: //p')"
pdf_manifest=crates/pdf/native/archives.json
pdf_url="$(jq -er --arg target "$pdf_target" '.[$target].url' "$pdf_manifest")"
pdf_sha256="$(jq -er --arg target "$pdf_target" '.[$target].sha256' "$pdf_manifest")"
export MK_PDFIUM_DIR="$(crates/pdf/native/install.sh "$pdf_target" "$pdf_url" "$pdf_sha256" "$HOME/.cache/mk-pdfium")"
cargo test --locked -p mk-pdf
```

交叉编译时将 `pdf_target` 设为对应的 Rust target。清单包含 Apple Silicon macOS、iOS 真机和模拟器、x86_64 Linux 和两个 Android ABI。绑定生成需要 bindgen 0.73.2 所支持的 libclang 版本，必要时设置 `LIBCLANG_PATH` 指向 Xcode toolchain 的 `usr/lib` 或 Linux 的 libclang 目录。Cargo 的 `build.rs` 从 `MK_PDFIUM_DIR` 读取头文件和静态库。

iOS 两个目标分别使用对应归档，设置 `IPHONEOS_DEPLOYMENT_TARGET=27.0`，构建时链接系统 libc++、CoreGraphics、CoreFoundation。Android 用 NDK r28c、cargo-ndk 4.1.2 和 API 34 交叉链接。

`pdf.yml` 的 Linux 和 Android 任务用归档 SHA-256 作为缓存键。首次安装由 `install.sh` 校验 TGZ 的 SHA-256，再解压并检查目标和源码提交。命中时复用已安装目录。Android 任务还用相同导出和 release 配置分别链接 `FakePdfExtractor` 与 `PdfiumExtractor`，对两份探针 `.so` 执行 `llvm-strip --strip-all` 并输出字节差。探针检查 PDFium 静态符号、动态依赖和 16 KiB LOAD 对齐，正式 core 的产物尺寸在 B3f 测量。

## 升级 PDFium

升级 PDFium 版本或补丁时用 `crates/pdf/native/build.sh <目标> <构建目录>` 从固定源码构建静态归档。Apple 构建需要 Xcode 27.1，Linux 和 Android 构建使用 x86_64 Linux，需 Git、Python、Ninja、pkg-config 和对应的 C/C++ 工具链。各目标使用各自的构建目录，iOS 真机和模拟器可以依次复用同一个 iOS 构建目录。

Linux GNU 构建保留 Chromium 的 Debian Bullseye sysroot。构建脚本应用 Unicode 表兼容补丁，用推导长度的常量数组避开该 sysroot 的 libstdc++ 对 65,536 项 `std::to_array` 的编译错误，保留表内容和长度检查。

`build.sh` 固定 PDFium、depot_tools 与依赖清单，并校验上游打包脚本的 SHA-256。原生构建关闭需要 Chromium Rust 的字体和图像功能。构建目录下的 `artifact/` 含目标目录、`pdfium-<target>.tgz` 与校验文件。归档保留 `include/`、`lib/libpdfium.a`、完整 GN 参数、源码提交、工具版本与许可文件。分发产物时随附 `LICENSE` 和 `licenses/`，并核对 `dependencies.txt`、实际链接的静态库和 C++ 运行时归属。

手动运行 `pdfium-archives.yml` 生成待发布归档。发布后，从该版本附件 `pdfium-archives.json` 中的 `tag`、各目标的 `file` 和 `sha256` 生成 `crates/pdf/native/archives.json`，保留正式资产的下载地址和校验值。 [当前归档清单](https://github.com/CHEN010615/mk-core/releases/download/pdfium-8193-1/pdfium-archives.json) · [PDFium 源码](https://pdfium.googlesource.com/pdfium/+/ae33e57aff13857a4dd73b4bf59d399ab6d51da7) · [上游发布说明](https://github.com/bblanchon/pdfium-binaries/blob/02feff9f75486f5caac18147db45087b6ffbbec6/README.md#static-builds)

## 测试夹具

在仓库根目录执行 `python3 crates/pdf/tests/fixtures/generate.py`，用标准库重生成各 PDF。夹具包含合成内嵌字形、英文、含代理对和 ToUnicode 多标量映射的中文、分栏、裁剪外文字、继承/显式框、旋转及两种密码行为。`text.golden`、`layout.golden` 保存文字、Unicode 标量偏移及保留到 0.01 pt 的完整字形框基准。使用锁定的原生归档运行 `cargo test --locked -p mk-pdf` 对比基准。
