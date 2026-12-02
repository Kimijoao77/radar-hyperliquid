"""Confere que o copia-rs (Rust) faz exatamente as mesmas contas do Python (lab/copia.py e vivo/copia.py).

Gera milhares de cenários aleatórios (subconta, preços, livro de ofertas, mudanças da carteira, quedas de preço que
disparam a parada de proteção, liquidação, carteira que sai do radar), roda cada um nas funções do Python e no
binário Rust (`copia-rs conferir`) e compara a subconta no fim, as ordens e os motivos de pulo.

Uso: python3 vivo/rs/conferir.py [binário] [n]   (da raiz do repositório)
"""
from __future__ import annotations

import copy
import json
import math
import random
import subprocess
import sys
from pathlib import Path

RAIZ = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(RAIZ))
from lab import copia as C  # noqa: E402
from vivo import copia as V  # noqa: E402


class P:
    def __init__(self, p):
        self.p = p

    def em(self, m, t=None):
        return self.p.get(m)

    ultimo = em


def aplicar_py(sc, moeda, frac, var, precos, livro, t, log):
    """vivo.copia.CopiaAoVivo.aplicar sem o objeto (mesmas linhas)."""
    q = sc["pos"].get(moeda, (0.0, 0.0))[0]
    if frac == 0 and q == 0:
        return None
    if frac is None:
        return "sem saldo da carteira"
    meio = precos.em(moeda)
    if meio is None:
        return "sem preço"
    pat = C.patrimonio(sc, precos, t)
    if pat <= 0:
        return "subconta zerada"
    alvo_valor = frac * sc["fator"] * pat
    teto = var["teto"] * pat - C.exposicao(sc, precos, t, sem=moeda)
    if abs(alvo_valor) > max(0.0, teto):
        alvo_valor = (1 if alvo_valor > 0 else -1) * max(0.0, teto)
    alvo = alvo_valor / meio
    delta = alvo - q
    if abs(delta) * meio < C.MINIMO and not (alvo == 0 and q != 0):
        return "ordem pequena"
    preco = V.preco_no_livro(livro, delta, meio)
    C.negociar(sc, moeda, delta, preco, t, log)
    sc["expo_max"] = max(sc["expo_max"], C.exposicao(sc, precos, t) / max(1e-9, C.patrimonio(sc, precos, t)))
    return None


MOEDAS = ["BTC", "ETH", "SOL", "HYPE", "DOGE", "kPEPE"]


def cenario(rng: random.Random) -> dict:
    var = rng.choice(list(C.VARIANTES))
    sc = C.nova_subconta("0xabc", 0, rng.choice([1.0, 0.5, rng.uniform(0.05, 1.0)]))
    base = {m: rng.uniform(0.001, 100000) for m in MOEDAS}
    passos = []
    t = 1_000
    for _ in range(rng.randint(3, 25)):
        t += rng.randint(1, 600_000)
        for m in base:
            base[m] *= math.exp(rng.gauss(0, rng.choice([0.01, 0.05, 0.3])))
        precos = {m: p for m, p in base.items() if rng.random() > 0.05}
        tipo = rng.choices(["aplicar", "conferir", "fechar"], [8, 3, 0.3])[0]
        p = {"tipo": tipo, "t": t, "precos": precos}
        if tipo == "aplicar":
            m = rng.choice(MOEDAS)
            p["moeda"] = m
            p["frac"] = rng.choice([0.0, None, round(rng.uniform(-8, 8), 6), round(rng.uniform(-0.5, 0.5), 6)])
            meio = base[m]
            if rng.random() < 0.7:
                p["livro"] = [[[meio * (1 - 0.0002 * (i + 1)), rng.uniform(0.0001, 50) * 1000 / meio] for i in range(rng.randint(0, 6))],
                              [[meio * (1 + 0.0002 * (i + 1)), rng.uniform(0.0001, 50) * 1000 / meio] for i in range(rng.randint(0, 6))]]
            else:
                p["livro"] = None
        passos.append(p)
    return {"var": var, "sub": sc, "passos": passos}


def rodar_py(c: dict) -> dict:
    sc = copy.deepcopy(c["sub"])
    var = {**C.VARIANTES[c["var"]], "atraso_s": 0}
    log, pulos = [], []
    for p in c["passos"]:
        pr = P(p["precos"])
        if p["tipo"] == "aplicar":
            livro = None if p["livro"] is None else {"levels": [[{"px": str(a), "sz": str(b)} for a, b in lado] for lado in p["livro"]]}
            pulos.append(aplicar_py(sc, p["moeda"], p["frac"], var, pr, livro, p["t"], log))
        elif p["tipo"] == "conferir":
            C.conferir(sc, pr, p["t"], var, log)
        else:
            C.fechar_tudo(sc, pr, p["t"], log, "saiu do radar")
    return {"sub": sc, "log": log, "pulos": pulos}


def perto(a, b, caminho, erros):
    if isinstance(a, dict):
        if set(a) != set(b):
            erros.append(f"{caminho}: chaves {sorted(set(a) ^ set(b))}")
            return
        for k in a:
            perto(a[k], b[k], f"{caminho}.{k}", erros)
    elif isinstance(a, (list, tuple)):
        if len(a) != len(b):
            erros.append(f"{caminho}: {len(a)} × {len(b)} itens")
            return
        for i, (x, y) in enumerate(zip(a, b)):
            perto(x, y, f"{caminho}[{i}]", erros)
    elif isinstance(a, float) or isinstance(b, float):
        if a is None or b is None or not math.isclose(a, b, rel_tol=1e-9, abs_tol=1e-9):
            erros.append(f"{caminho}: {a} × {b}")
    elif a != b:
        erros.append(f"{caminho}: {a!r} × {b!r}")


def main() -> int:
    binario = sys.argv[1] if len(sys.argv) > 1 else str(RAIZ / "vivo/rs/target/release/copia-rs")
    n = int(sys.argv[2]) if len(sys.argv) > 2 else 3000
    rng = random.Random(20261202)
    cens = [cenario(rng) for _ in range(n)]
    # as variantes do Rust têm que ser as do laboratório
    py = [rodar_py(c) for c in cens]
    saida = subprocess.run([binario, "conferir"], input=json.dumps(cens), capture_output=True, text=True, check=True).stdout
    rs = json.loads(saida)
    ruins = 0
    for i, (a, b) in enumerate(zip(py, rs)):
        a = json.loads(json.dumps(a))          # tuplas viram listas, como no JSON do Rust
        erros: list[str] = []
        perto(a, b, f"cenário {i}", erros)
        if erros:
            ruins += 1
            if ruins <= 5:
                print("\n".join(erros[:6]))
    ordens = sum(len(x["log"]) for x in py)
    print(f"{n} cenários, {ordens} ordens: {n - ruins} iguais, {ruins} diferentes")
    return 1 if ruins else 0


if __name__ == "__main__":
    sys.exit(main())
