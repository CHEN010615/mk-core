# Fake PDF 坐标夹具

[`sample.pdf`](sample.pdf) 有 10 页，包含 Fake 检索和问答引用使用的十段原文。[`passages.json`](passages.json) 保留片段顺序。每条记录包含检索使用的 `text`、生成 PDF 用的断行位置 `line_break` 和 api-v0 §6 定义的 `location`。修改原文或断行后，重新运行生成脚本。

| `Location.page` | 页面与绘制结果 |
| --- | --- |
| 0 | [普通页，片段跨两行](ordinary-multiline.png) |
| 1 | [页面字典有 `/Rotate 90`，显示时文字朝上](rotated.png) |
| 2 | [裁剪框左下角为 (36, 48) 点](offset-crop.png) |

生成脚本重新打开 PDF，用 PDFium 找到每行原文，取该行非空白字符的完整字形框（`FPDFText_GetLooseCharBox`）的并集。以 MediaBox 左下角为原点保存 `rects` 和 `crop_box`，单位为点，y 轴向上。将字符框映射到裁剪后的显示页，旋转 0° 时从裁剪框左上角计量，顺时针旋转 90° 时裁剪框底边成为显示页左边、左边成为显示页顶边。分别除以显示页的宽高得到 `display_rects`。

脚本渲染十页，逐个检查归一化矩形映射到位图后的边与 PDFium 的坐标转换结果相差至多 1 像素，并核对矩形覆盖的是渲染后的深蓝色文字。上表三张图中的黄色矩形使用同一批 `display_rects` 绘制。

从仓库根目录执行下列命令重新生成夹具。PDF 内嵌 Noto Sans SC Regular 的字形子集。下载地址固定到上游提交，脚本校验字体文件的 SHA-256。[Noto Sans CJK 的 SIL Open Font License 1.1](https://github.com/notofonts/noto-cjk/blob/f8d157532fbfaeda587e826d4cd5b21a49186f7c/Sans/LICENSE)

```sh
curl -fsSL https://raw.githubusercontent.com/notofonts/noto-cjk/f8d157532fbfaeda587e826d4cd5b21a49186f7c/Sans/Variable/TTF/Subset/NotoSansSC-VF.ttf -o /tmp/mk-a3-noto-sans-sc.ttf
uv run --python 3.12 --no-project \
  --with fonttools==4.61.1 --with reportlab==4.4.10 \
  --with pypdfium2==5.3.0 --with pillow==13.0.0 \
  python crates/api/fixtures/pdf/generate.py /tmp/mk-a3-noto-sans-sc.ttf
```

在 macOS 上从仓库根目录用 PDFKit 核对原文：

```sh
swift crates/api/fixtures/pdf/check-pdfkit.swift
```

校验程序按顺序调用 `PDFPage.selection(for:)` 读取每个 `rects` 矩形，拼接文字并去除空白，然后与同样去除空白的原文比较。全部十段一致时输出 `PDFKit matched 10/10 passages`。
