"""Repair source-name collisions in the temporary UniFFI 0.33 Kotlin output."""

import re
import sys
from pathlib import Path


def replace_once(text: str, old: str, new: str) -> str:
    if text.count(old) != 1:
        raise ValueError(f"Expected exactly one generated Kotlin fragment: {old!r}")
    return text.replace(old, new)


def repair(source: str) -> str:
    for callback in ("FileSource", "FolderSource"):
        declaration = f"open class {callback}Impl: Disposable, AutoCloseable, {callback}"
        start = source.index(declaration)
        end = source.index("internal inline fun <R> callWithHandle", start)
        wrapper = replace_once(
            source[start:end],
            declaration,
            f"open class {callback}Impl: Disposable, {callback}",
        )
        # Retain the native trait's close() and use Disposable.destroy() for handles.
        wrapper = replace_once(
            wrapper,
            "    @Synchronized\n    override fun close() {\n        this.destroy()\n    }\n\n",
            "",
        )
        source = source[:start] + wrapper + source[end:]

    start = source.index("sealed class AdapterException:")
    end = source.index("public object FfiConverterTypeAdapterError", start)
    exceptions = source[start:end]
    for variant in ("Io", "Unexpected"):
        start_variant = exceptions.index(f"class {variant}(")
        end_variant = exceptions.index("\n    }", start_variant)
        broken = exceptions[start_variant:end_variant]
        fixed = replace_once(broken, "val `message`: kotlin.String", "override val `message`: kotlin.String")
        fixed, count = re.subn(
            r'\n        override val message\n            get\(\) = "message=\$\{ `message` \}"',
            "",
            fixed,
        )
        if count != 1:
            raise ValueError(f"Expected a redundant message getter in AdapterException.{variant}")
        exceptions = exceptions[:start_variant] + fixed + exceptions[end_variant:]
    return source[:start] + exceptions + source[end:]


if __name__ == "__main__":
    binding = Path(sys.argv[1])
    binding.write_text(repair(binding.read_text(encoding="utf-8")), encoding="utf-8")
