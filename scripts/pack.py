#!/usr/bin/env python3
"""把编译好的 wasm 与清单打成 Agent2API 提供商插件包，并写出同名 .sha256。

产物：dist/{id}-{version}-wasm32-unknown-unknown.zip
     dist/{id}-{version}-wasm32-unknown-unknown.zip.sha256
只用标准库，在仓库根目录或任意目录运行均可。
"""

import hashlib
import json
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WASM = ROOT / "target" / "wasm32-unknown-unknown" / "release" / "amd_token_factory.wasm"
DIST = ROOT / "dist"


def main() -> None:
    pack = json.loads((ROOT / "pack.json").read_text(encoding="utf-8"))
    entry = pack["entry"]["wasm32-unknown-unknown"]
    if entry != WASM.name:
        raise SystemExit(f"pack.json 入口 {entry} 与编译产物 {WASM.name} 不一致")
    if not WASM.is_file():
        raise SystemExit(f"找不到编译产物 {WASM}，请先执行 cargo build --release --target wasm32-unknown-unknown")

    DIST.mkdir(exist_ok=True)
    name = f"{pack['id']}-{pack['version']}-wasm32-unknown-unknown.zip"
    out = DIST / name
    files = [
        ("pack.json", ROOT / "pack.json"),
        ("wasm.json", ROOT / "wasm.json"),
        (entry, WASM),
        ("assets/logo.png", ROOT / "assets" / "logo.png"),
    ]
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
        for arc, path in files:
            if not path.is_file():
                raise SystemExit(f"缺少打包文件 {path}")
            z.write(path, arc)

    digest = hashlib.sha256(out.read_bytes()).hexdigest()
    (DIST / f"{name}.sha256").write_text(f"{digest}  {name}\n", encoding="utf-8")
    print(f"{out}  {out.stat().st_size} bytes  sha256={digest}")


if __name__ == "__main__":
    main()
