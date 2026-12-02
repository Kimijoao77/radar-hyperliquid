"""Roda o gêmeo em Python (vivo/copia.py) e o copia-rs (Rust) AO MESMO TEMPO, partindo do mesmo laboratório, por N
minutos, e compara: quantas mudanças cada um viu, em quanto tempo (atraso de detecção) e o resultado de cada cópia.
Usado pelo fluxo "Copy em Rust" (GitHub). Simulação: sem dinheiro e sem chave.

Uso (da raiz): python3 vivo/rs/lado_a_lado.py [minutos] [binário]
"""
from __future__ import annotations

import json
import statistics
import subprocess
import sys
import time
from pathlib import Path

RAIZ = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(RAIZ))


def main() -> int:
    minutos = int(sys.argv[1]) if len(sys.argv) > 1 else 20
    binario = sys.argv[2] if len(sys.argv) > 2 else str(RAIZ / "vivo/rs/target/release/copia-rs")
    from radar.api import Hyperliquid
    from vivo.copia import CopiaAoVivo

    for f in ["vivo/dados/copia_estado.json", "vivo/dados/copia_rs_estado.json"]:
        (RAIZ / f).unlink(missing_ok=True)          # os dois partem do laboratório de agora
    rs = subprocess.Popen([binario, "--raiz", str(RAIZ), "--minutos", str(minutos)], stdout=subprocess.PIPE, text=True)
    api = Hyperliquid(por_minuto=600)
    py = CopiaAoVivo(RAIZ, api, lambda: int(time.time() * 1000))
    fim = time.time() + minutos * 60
    while time.time() < fim:
        py.passo(int(time.time() * 1000))
        time.sleep(0.2)
    py.fechar()
    saida_rs = rs.communicate(timeout=180)[0]
    a = json.loads((RAIZ / "vivo/gemeo/saida/copia_fiel.json").read_text())
    b = json.loads((RAIZ / "vivo/gemeo/saida/copia_rs.json").read_text())
    mud_py = [m for m in py.est["mudancas"] if m.get("de") is not None]
    at_py = [m["atraso_ms"] for m in mud_py if "atraso_ms" in m]
    mud_rs = [m for m in b.get("mudancas", []) if m.get("de") is not None] if "mudancas" in b else None
    if mud_rs is None:
        try:
            mud_rs = [m for m in json.loads((RAIZ / "vivo/dados/copia_rs_estado.json").read_text()).get("mudancas", []) if m.get("de") is not None]
        except Exception:  # noqa: BLE001
            mud_rs = []
    curta = lambda m: {"w": m["w"][:8], "moeda": m["moeda"], "de": m["de"], "para": m["para"], "t": m["t"],
                       **({"fonte": m["fonte"]} if "fonte" in m else {}), **({"atraso_ms": m["atraso_ms"]} if m.get("atraso_ms") is not None else {})}
    res = {
        "minutos": minutos, "quando": int(time.time() * 1000),
        "python": {"mudancas": len(mud_py), "atraso_deteccao_ms": statistics.median(at_py) if at_py else None,
                   "medidas": len(at_py), "volta_s": a["maquina"].get("volta_s"), "falhas": len(py.falhas),
                   "carteiras": len(py.carteiras()), "lista": [curta(m) for m in mud_py][-40:],
                   "retorno": {k: v["retorno"] for k, v in a["variantes"].items()},
                   "ordens": {k: v["ordens"] for k, v in a["variantes"].items()}},
        "rust": {"mudancas": b["maquina"]["mudancas"], "pelo_websocket": b["maquina"]["pelo_websocket"],
                 "pela_varredura": b["maquina"]["pela_varredura"], "atraso_deteccao_ms": (b["maquina"]["atraso_deteccao_ms"] or {}).get("mediana"),
                 "medidas": (b["maquina"]["atraso_deteccao_ms"] or {}).get("medidas"), "negocios_vistos": b["maquina"]["negocios_vistos"],
                 "moedas": b["maquina"]["moedas_assinadas"], "reconexoes": b["maquina"]["reconexoes"],
                 "falhas": b["maquina"].get("falhas_1h"), "carteiras": b["maquina"].get("carteiras_olhadas"), "lista": [curta(m) for m in mud_rs][-40:],
                 "retorno": {k: v["retorno"] for k, v in b["variantes"].items()},
                 "ordens": {k: v["ordens"] for k, v in b["variantes"].items()}},
        "semente": {"python": (a.get("semente") or {}).get("retorno"), "rust": (b.get("semente") or {}).get("retorno")},
    }
    print(json.dumps(res, ensure_ascii=False, indent=1))
    print("saída do copia-rs:", saida_rs.strip()[:500])
    destino = RAIZ / "vivo/gemeo/saida/rust_x_python.json"
    hist = json.loads(destino.read_text()) if destino.exists() else {"testes": []}
    hist["testes"] = ([res] + hist["testes"])[:30]
    destino.write_text(json.dumps(hist, ensure_ascii=False, indent=1))
    return 0


if __name__ == "__main__":
    sys.exit(main())
