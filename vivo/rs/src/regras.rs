//! As regras da cópia, as MESMAS do laboratório (lab/copia.py) e do gêmeo em Python (vivo/copia.py), passadas para
//! Rust linha a linha e na mesma ordem das contas (para os números saírem iguais). Qualquer mudança lá tem que vir
//! para cá também: o teste `vivo/rs/conferir.py` roda os mesmos cenários nos dois e compara.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use indexmap::IndexMap;
use std::collections::BTreeMap;

pub const TAXA: f64 = 0.00045; // taxa de quem executa a mercado na Hyperliquid
pub const ESCORREGA: f64 = 0.0005; // escorregamento por ordem
pub const MINIMO: f64 = 10.0; // ordem mínima da Hyperliquid (US$)
pub const CAPITAL: f64 = 1000.0; // cada subconta

#[derive(Clone, Debug)]
pub struct Variante {
    pub id: &'static str,
    pub nome: &'static str,
    pub atraso_s: i64, // o que o laboratório supõe (ao vivo a ordem sai na hora: só informação)
    pub teto: f64,
    pub alvo: Option<f64>,
    pub parada: Option<f64>,
    pub filtro: bool,
    pub duracao_minima_min: f64,
    pub classes: &'static [&'static str],
}

/// lab/copia.py VARIANTES (com TODAS). O conferir.py confere que continuam iguais.
pub fn variantes() -> Vec<Variante> {
    let v = |id, nome, atraso_s, teto, alvo, parada, dur, classes| Variante {
        id, nome, atraso_s, teto, alvo: Some(alvo), parada: Some(parada), filtro: true, duracao_minima_min: dur, classes,
    };
    vec![
        v("seletiva", "Copy trading", 60, 3.0, 2.0, 0.25, 30.0, &[]),
        v("rapida", "Copy rápido (10 s)", 10, 3.0, 2.0, 0.25, 30.0, &[]),
        v("agressiva", "Copy agressivo (4×)", 60, 6.0, 4.0, 0.35, 30.0, &[]),
        v("habilidade", "Copy só das de habilidade", 60, 3.0, 2.0, 0.25, 30.0, &["Habilidade provável"]),
        v("longas", "Copy de quem segura horas", 60, 3.0, 2.0, 0.25, 180.0, &[]),
        Variante { id: "todas", nome: "Copy de todas (sem filtro)", atraso_s: 60, teto: 10.0, alvo: None, parada: None,
                   filtro: false, duracao_minima_min: 0.0, classes: &[] },
    ]
}

impl Variante {
    /// As regras no mesmo formato do Python ({k: var[k] for k in var if k != "nome"}, com atraso_s 0 ao vivo).
    pub fn regras(&self) -> Value {
        let mut m = Map::new();
        m.insert("atraso_s".into(), json!(0));
        m.insert("teto".into(), json!(self.teto));
        m.insert("alvo".into(), json!(self.alvo));
        m.insert("parada".into(), json!(self.parada));
        m.insert("filtro".into(), json!(self.filtro));
        if self.filtro {
            m.insert("duracao_minima_min".into(), json!(self.duracao_minima_min));
        }
        if !self.classes.is_empty() {
            m.insert("classes".into(), json!(self.classes));
        }
        m.insert("atraso_normal_s".into(), json!(self.atraso_s));
        Value::Object(m)
    }
}

/// Uma subconta do copiador: o mesmo dicionário do Python (nova_subconta), com os mesmos nomes de campo.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Sub {
    pub w: String,
    pub inicio: i64,
    pub capital: f64,
    pub colateral: f64,
    #[serde(default)]
    pub pos: IndexMap<String, (f64, f64)>, // moeda → (quantidade, preço médio), na ordem de entrada (como o dict do Python)
    pub pico: f64,
    pub vivo: bool,
    #[serde(default)]
    pub parou: Option<String>,
    #[serde(default)]
    pub parou_em: Option<i64>,
    #[serde(default)]
    pub taxas: f64,
    #[serde(default)]
    pub ordens: i64,
    #[serde(default)]
    pub ult: i64,
    #[serde(default = "um")]
    pub fator: f64,
    #[serde(default)]
    pub patrimonio: f64,
    #[serde(default)]
    pub expo_max: f64,
}
fn um() -> f64 {
    1.0
}

impl Sub {
    pub fn nova(w: &str, inicio: i64, fator: f64) -> Sub {
        Sub { w: w.to_string(), inicio, capital: CAPITAL, colateral: CAPITAL, pos: IndexMap::new(), pico: CAPITAL,
              vivo: true, parou: None, parou_em: None, taxas: 0.0, ordens: 0, ult: inicio, fator, patrimonio: CAPITAL,
              expo_max: 0.0 }
    }
}

/// O preço de agora de cada moeda (faz o papel do PrecosVivos do Python).
pub trait Precos {
    fn em(&self, moeda: &str) -> Option<f64>;
}
impl Precos for BTreeMap<String, f64> {
    fn em(&self, moeda: &str) -> Option<f64> {
        self.get(moeda).copied()
    }
}
impl Precos for std::collections::HashMap<String, f64> {
    fn em(&self, moeda: &str) -> Option<f64> {
        self.get(moeda).copied()
    }
}

/// Python round(x, n): o arredondamento correto do valor binário (empate vai para o par).
pub fn arred(x: f64, casas: i32) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let s = format!("{:.*}", casas as usize, x); // o Rust formata com arredondamento exato, empate para o par
    s.parse().unwrap_or(x)
}

pub fn copiavel_mercado(moeda: &str) -> bool {
    !(moeda.starts_with('@') || moeda.contains('/') || moeda.contains(':'))
}

pub fn perto(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * 1f64.max(a.abs()).max(b.abs())
}

pub fn patrimonio(sc: &Sub, p: &dyn Precos) -> f64 {
    let mut total = sc.colateral;
    for (m, (q, a)) in &sc.pos {
        if let Some(px) = p.em(m) {
            total += q * (px - a);
        }
    }
    total
}

pub fn exposicao(sc: &Sub, p: &dyn Precos, sem: Option<&str>) -> f64 {
    let mut s = 0.0;
    for (m, (q, _)) in &sc.pos {
        if Some(m.as_str()) == sem {
            continue;
        }
        if let Some(px) = p.em(m) {
            s += q.abs() * px;
        }
    }
    s
}

/// lab.copia.negociar: executa `delta` (com sinal) a `preco`: preço médio, lucro realizado e taxa.
pub fn negociar(sc: &mut Sub, moeda: &str, delta: f64, preco: f64, t: i64, log: Option<&mut Vec<Value>>, motivo: &str) {
    let (q, a) = sc.pos.get(moeda).copied().unwrap_or((0.0, 0.0));
    let taxa = delta.abs() * preco * TAXA;
    let mut realizado = 0.0;
    let (mut nq, mut na);
    if q == 0.0 || q * delta > 0.0 {
        nq = q + delta;
        na = if nq != 0.0 { (q * a + delta * preco) / nq } else { 0.0 };
    } else {
        let fecha = delta.abs().min(q.abs());
        realizado = fecha * (preco - a) * if q > 0.0 { 1.0 } else { -1.0 };
        nq = q + delta;
        if nq.abs() < 1e-12 {
            nq = 0.0;
            na = 0.0;
        } else if nq * q < 0.0 {
            na = preco; // virou de lado: o resto abre no preço de agora
        } else {
            na = a;
        }
    }
    sc.colateral += realizado - taxa;
    sc.taxas += taxa;
    sc.ordens += 1;
    if nq == 0.0 {
        sc.pos.shift_remove(moeda);
    } else {
        sc.pos.insert(moeda.to_string(), (nq, na));
    }
    if let Some(log) = log {
        let mut o = json!({"t": t, "w": sc.w, "moeda": moeda, "lado": if delta > 0.0 {"compra"} else {"venda"},
            "valor": arred(delta.abs() * preco, 2), "px": arred(preco, 6), "realizado": arred(realizado, 2),
            "resultado": arred(realizado - taxa, 2)});
        if !motivo.is_empty() {
            o["obs"] = json!(motivo);
        }
        log.push(o);
    }
}

pub fn fechar_tudo(sc: &mut Sub, p: &dyn Precos, t: i64, mut log: Option<&mut Vec<Value>>, motivo: &str) {
    let abertas: Vec<(String, f64)> = sc.pos.iter().map(|(m, (q, _))| (m.clone(), *q)).collect();
    for (m, q) in abertas {
        let Some(px) = p.em(&m) else { continue };
        let preco = if q > 0.0 { px * (1.0 - ESCORREGA) } else { px * (1.0 + ESCORREGA) };
        negociar(sc, &m, -q, preco, t, log.as_deref_mut(), motivo);
    }
}

/// lab.copia.conferir: liquidação (zerou) e parada de proteção (caiu X % do pico).
pub fn conferir(sc: &mut Sub, p: &dyn Precos, t: i64, var: &Variante, log: Option<&mut Vec<Value>>) {
    let pat = patrimonio(sc, p);
    sc.pico = sc.pico.max(pat);
    if pat <= 0.0 {
        sc.colateral = 0.0;
        sc.pos.clear();
        sc.vivo = false;
        sc.parou = Some("liquidada: a subconta zerou".into());
        sc.parou_em = Some(t);
    } else if let Some(parada) = var.parada {
        if parada != 0.0 && pat < (1.0 - parada) * sc.pico {
            fechar_tudo(sc, p, t, log, "parada de proteção");
            sc.vivo = false;
            sc.parou = Some(format!("parada: caiu {} % do pico", (100.0 * parada).round() as i64));
            sc.parou_em = Some(t);
        }
    }
    sc.patrimonio = arred(if sc.vivo { patrimonio(sc, p) } else { sc.colateral }, 2);
}

/// vivo/copia.py preco_no_livro: preço médio de executar |delta| a mercado agora, comendo o livro.
/// `niveis`: [compras, vendas], cada nível (px, sz), do melhor para o pior.
pub fn preco_no_livro(livro: Option<&[Vec<(f64, f64)>; 2]>, delta: f64, meio: f64) -> f64 {
    let mut pior = if delta > 0.0 { meio * (1.0 + ESCORREGA) } else { meio * (1.0 - ESCORREGA) };
    let Some(livro) = livro else { return pior };
    let niveis = &livro[if delta > 0.0 { 1 } else { 0 }];
    let (mut falta, mut custo) = (delta.abs(), 0.0);
    for &(px, sz) in niveis {
        let pega = falta.min(sz);
        custo += pega * px;
        falta -= pega;
        pior = if delta > 0.0 { px * (1.0 + ESCORREGA) } else { px * (1.0 - ESCORREGA) };
        if falta <= 1e-12 {
            break;
        }
    }
    if falta > 1e-12 {
        custo += falta * pior;
    }
    custo / delta.abs()
}

/// vivo/copia.py CopiaAoVivo.aplicar, a parte depois de conferir a fração: leva a subconta para a proporção nova
/// da carteira (frac = valor da posição dela na moeda ÷ saldo dela, com sinal).
#[allow(clippy::too_many_arguments)]
fn ajustar(sc: &mut Sub, moeda: &str, frac: f64, var: &Variante, p: &dyn Precos,
                    livro: Option<&[Vec<(f64, f64)>; 2]>, t: i64, log: &mut Vec<Value>, q: f64) -> Option<&'static str> {
    let Some(meio) = p.em(moeda) else { return Some("sem preço") };
    let pat = patrimonio(sc, p);
    if pat <= 0.0 {
        return Some("subconta zerada");
    }
    let mut alvo_valor = frac * sc.fator * pat;
    let teto = var.teto * pat - exposicao(sc, p, Some(moeda));
    if alvo_valor.abs() > 0f64.max(teto) {
        alvo_valor = if alvo_valor > 0.0 { 1.0 } else { -1.0 } * 0f64.max(teto);
    }
    let alvo = alvo_valor / meio;
    let delta = alvo - q;
    if delta.abs() * meio < MINIMO && !(alvo == 0.0 && q != 0.0) {
        return Some("ordem pequena");
    }
    let preco = preco_no_livro(livro, delta, meio);
    negociar(sc, moeda, delta, preco, t, Some(log), "");
    let pat2 = patrimonio(sc, p);
    sc.expo_max = sc.expo_max.max(exposicao(sc, p, None) / 1e-9f64.max(pat2));
    None
}

/// vivo/copia.py CopiaAoVivo.aplicar: volta None (feito, ou nada a fazer) ou o motivo de ter pulado. A fração falta
/// quando a conta dela não mostra saldo.
#[allow(clippy::too_many_arguments)]
pub fn aplicar_item(sc: &mut Sub, moeda: &str, frac: Option<f64>, var: &Variante, p: &dyn Precos,
                    livro: Option<&[Vec<(f64, f64)>; 2]>, t: i64, log: &mut Vec<Value>) -> Option<&'static str> {
    let q = sc.pos.get(moeda).map(|x| x.0).unwrap_or(0.0);
    if frac == Some(0.0) && q == 0.0 {
        return None;
    }
    let Some(frac) = frac else { return Some("sem saldo da carteira") };
    ajustar(sc, moeda, frac, var, p, livro, t, log, q)
}

/// lab.copia.copiavel: para as variantes com filtro, dá para copiar? (c = a carteira no relatorio.json do radar)
pub fn copiavel(c: &Value, var: &Variante) -> (bool, String) {
    if !var.filtro {
        return (true, String::new());
    }
    if !var.classes.is_empty() {
        let cl = c.get("classe_nome").and_then(Value::as_str).unwrap_or("");
        if !var.classes.contains(&cl) {
            let nomes: Vec<String> = var.classes.iter().map(|x| x.to_lowercase()).collect();
            return (false, format!("é {}: esta cópia só segue {}", if cl.is_empty() { "sem classe" } else { cl }, nomes.join(", ")));
        }
    }
    let dur = c.pointer("/geral/duracao_mediana_min").and_then(Value::as_f64);
    match dur {
        Some(d) if d >= var.duracao_minima_min => {}
        _ => {
            let txt = c.pointer("/geral/duracao_mediana_min").map(py_repr).unwrap_or_else(|| "None".into());
            return (false, format!("segura as posições {txt} min (mediana): curto demais para copiar com atraso"));
        }
    }
    let ok = c.pointer("/copiavel/ok").and_then(Value::as_bool).unwrap_or(false);
    if !ok {
        let m = c.pointer("/copiavel/motivo").and_then(Value::as_str).filter(|s| !s.is_empty())
            .unwrap_or("o radar diz que não dá para copiar");
        return (false, m.to_string());
    }
    (true, String::new())
}

/// Como o Python escreve um número numa frase (30 → "30", 12.5 → "12.5").
fn py_repr(v: &Value) -> String {
    match v {
        Value::Number(n) => n.to_string(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

/// lab.copia.fator_de: quanto da fração da carteira a subconta copia.
pub fn fator_de(c: &Value, var: &Variante) -> f64 {
    let Some(alvo) = var.alvo else { return 1.0 };
    let x = c.pointer("/copia/alavancagem/exposicao_mediana").and_then(Value::as_f64).filter(|x| *x != 0.0)
        .or_else(|| c.pointer("/estilo/alavancagem_mediana").and_then(Value::as_f64));
    match x {
        Some(x) if x > 0.0 => 0.05f64.max(1f64.min(alvo / x)),
        _ => 1.0,
    }
}

/// lab.copia.resumo
pub fn resumo<'a>(subs: impl Iterator<Item = &'a Sub>) -> Value {
    let (mut cap, mut pat, mut n, mut vivas, mut taxas, mut ordens) = (0.0, 0.0, 0, 0, 0.0, 0i64);
    for s in subs {
        cap += s.capital;
        pat += s.patrimonio;
        n += 1;
        if s.vivo {
            vivas += 1;
        }
        taxas += s.taxas;
        ordens += s.ordens;
    }
    json!({"capital": arred(cap, 2), "saldo": arred(pat, 2), "retorno": if cap != 0.0 { arred(pat / cap - 1.0, 5) } else { 0.0 },
           "carteiras": n, "vivas": vivas, "taxas": arred(taxas, 2), "ordens": ordens})
}
