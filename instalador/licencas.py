"""Junta as licenças de tudo que vai dentro do instalador em `licencas/`. Rode depois de mudar dependências."""
import json
import subprocess
from pathlib import Path

AQUI = Path(__file__).parent
RAIZ = AQUI.parent
meta = json.loads(subprocess.run(["cargo", "metadata", "--offline", "--format-version", "1", "--filter-platform", "x86_64-pc-windows-msvc"],
                                 cwd=RAIZ, capture_output=True, check=True, encoding="utf-8").stdout)
pacotes = {p["id"]: p for p in meta["packages"]}
nos = {n["id"]: n for n in meta["resolve"]["nodes"]}
usados, fila = set(), [meta["resolve"]["root"]]
while fila:
    i = fila.pop()
    if i in usados:
        continue
    usados.add(i)
    # Só o que entra no programa: sem ferramentas de compilação e de teste.
    fila += [d["pkg"] for d in nos[i]["deps"] if any(k["kind"] is None for k in d["dep_kinds"])]
partes, sem = [], []
MIT = (AQUI / "licencas" / "bufferless.txt").read_text("utf-8")
MIT = MIT[MIT.index("Permission is hereby granted"):].strip()
for p in sorted((pacotes[i] for i in usados), key=lambda p: p["name"]):
    if not p["source"]:
        continue
    pasta = Path(p["manifest_path"]).parent
    textos = sorted(f for f in pasta.iterdir() if f.is_file() and f.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "UNLICENSE")))
    # Alguns pacotes MIT não trazem o arquivo: vai o texto padrão, com os autores que eles declaram.
    corpo = [f.read_text("utf-8", "replace").strip() for f in textos] or [f"Copyright (c) {', '.join(p['authors']) or p['name']}\n\n{MIT}"]
    partes.append(f"{'=' * 78}\n{p['name']} {p['version']}  |  {p['license']}\n{p['repository'] or ''}\n{'=' * 78}\n\n"
                  + "\n\n".join(corpo))
    if not textos:
        sem.append(f"{p['name']} ({p['license']})")
(AQUI / "licencas" / "bibliotecas-rust.txt").write_text("\n\n\n".join(partes), "utf-8")
print(len(partes), "bibliotecas; sem arquivo de licença próprio:", ", ".join(sem) or "nenhuma")
