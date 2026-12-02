//! Copy trading ao vivo em Rust (2/12/2026, pedido do João: testar o robô ao vivo em Rust, lado a lado com o atual).
//! SIMULAÇÃO: sem dinheiro, sem chave, nenhuma ordem de verdade. O mesmo robô do vivo/copia.py (mesmas cópias, mesmas
//! subcontas de partida, mesmas regras de regras.rs), com uma diferença de propósito, para medir se vale a pena:
//!
//! - o Python olha a conta de cada carteira a cada poucos segundos (fila de consultas) e só então vê a mudança;
//! - aqui a máquina assina pelo WebSocket da Hyperliquid os negócios de TODAS as moedas (o canal "trades" traz quem
//!   comprou e quem vendeu). Quando uma carteira do radar aparece num negócio, a conta dela é consultada na hora e a
//!   cópia sai na mesma volta. Uma varredura por REST a cada minuto pega o que o WebSocket deixar passar.
//!
//! Partida: o estado da cópia fiel do laboratório (lab/dados/copia_estado.json), como o gêmeo em Python.
//! Saída: vivo/gemeo/saida/copia_rs.json, no MESMO formato do copia_fiel.json (o Nexus lê com o mesmo código), com
//! "motor": "rust". Estado: vivo/dados/copia_rs_estado.json.
//!
//! Uso: copia-rs [--raiz DIR] [--minutos N]   (N: para depois de N minutos; sem N, roda até ser parado)
//!      copia-rs conferir < cenarios.json     (roda os cenários do vivo/rs/conferir.py e devolve os resultados)

mod regras;

use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use regras::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;

const INFO: &str = "https://api.hyperliquid.xyz/info";
const WS: &str = "wss://api.hyperliquid.xyz/ws";
const VERSAO: i64 = 1;
const MAX_LOG: usize = 300;
const MAX_CURVA: usize = 2000;
const MAX_MUDANCAS: usize = 400;
const PONTO_CURVA_MS: i64 = 60_000;
const RECENTE_MS: i64 = 3 * 3_600_000;
const PONTO_ANTIGO_MS: i64 = 10 * 60_000;
const HORA: i64 = 3_600_000;
const JANELA_SEMENTE_MS: i64 = 10 * 60_000;
const ESPERA_MS: u64 = 250; // depois do 1º negócio visto, espera os outros pedaços da mesma ordem antes de consultar
const VARREDURA_MS: i64 = 60_000;
const GRAVAR_MS: i64 = 60_000;

fn agora() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn ler(c: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(c).ok()?).ok()
}

fn gravar(c: &Path, v: &Value) -> Result<()> {
    if let Some(d) = c.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = c.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(v)?)?;
    std::fs::rename(&tmp, c)?;
    Ok(())
}

/// "2026-12-02 11:15 UTC", como o Python (strftime("%Y-%m-%d %H:%M UTC")).
fn texto_utc(ms: i64) -> String {
    let (dias, resto) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    // dias desde 1970 → data civil (algoritmo de Howard Hinnant)
    let z = dias + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let a = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{a:04}-{m:02}-{d:02} {:02}:{:02} UTC", resto / 3_600_000, (resto / 60_000) % 60)
}

fn mediana(v: &mut [f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = v.len();
    Some(if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 })
}

// ------------------------------------------------------------------ a API (REST), com orçamento de peso por minuto
struct Api {
    http: reqwest::Client,
    gastos: Mutex<Vec<(Instant, u32)>>,
    teto: u32,
    pub falhas: Mutex<Vec<i64>>,
}

impl Api {
    fn new(teto: u32) -> Api {
        Api { http: reqwest::Client::builder().timeout(Duration::from_secs(15)).build().unwrap(),
              gastos: Mutex::new(vec![]), teto, falhas: Mutex::new(vec![]) }
    }
    async fn gastar(&self, peso: u32) {
        loop {
            let espera = {
                let mut g = self.gastos.lock().await;
                let ag = Instant::now();
                g.retain(|(t, _)| ag.duration_since(*t) < Duration::from_secs(60));
                let usado: u32 = g.iter().map(|x| x.1).sum();
                if usado + peso <= self.teto || g.is_empty() {
                    g.push((ag, peso));
                    None
                } else {
                    Some(Duration::from_secs(60).saturating_sub(ag.duration_since(g[0].0)) + Duration::from_millis(50))
                }
            };
            match espera {
                None => return,
                Some(d) => tokio::time::sleep(d).await,
            }
        }
    }
    async fn post(&self, corpo: Value, peso: u32) -> Result<Value> {
        self.gastar(peso).await;
        let mut ultimo = anyhow!("sem resposta");
        for tentativa in 0..3 {
            match self.http.post(INFO).json(&corpo).send().await {
                Ok(r) if r.status().is_success() => return Ok(r.json().await?),
                Ok(r) => ultimo = anyhow!("HTTP {}", r.status()),
                Err(e) => ultimo = e.into(),
            }
            tokio::time::sleep(Duration::from_millis(300 * (tentativa + 1))).await;
        }
        self.falhas.lock().await.push(agora());
        Err(ultimo)
    }
    async fn estado(&self, w: &str) -> Result<Value> {
        self.post(json!({"type": "clearinghouseState", "user": w}), 2).await
    }
    async fn mids(&self) -> Result<Value> {
        self.post(json!({"type": "allMids"}), 2).await
    }
    async fn livro(&self, moeda: &str) -> Result<[Vec<(f64, f64)>; 2]> {
        let v = self.post(json!({"type": "l2Book", "coin": moeda}), 2).await?;
        let lado = |i: usize| -> Vec<(f64, f64)> {
            v.pointer(&format!("/levels/{i}")).and_then(Value::as_array).map(|a| {
                a.iter().filter_map(|n| Some((n.get("px")?.as_str()?.parse().ok()?, n.get("sz")?.as_str()?.parse().ok()?))).collect()
            }).unwrap_or_default()
        };
        Ok([lado(0), lado(1)])
    }
    async fn moedas(&self) -> Result<Vec<String>> {
        let v = self.post(json!({"type": "meta"}), 20).await?;
        Ok(v.get("universe").and_then(Value::as_array).map(|u| {
            u.iter().filter(|m| !m.get("isDelisted").and_then(Value::as_bool).unwrap_or(false))
                .filter_map(|m| m.get("name").and_then(Value::as_str).map(String::from)).collect()
        }).unwrap_or_default())
    }
    async fn fills_desde(&self, w: &str, inicio: i64) -> Result<Vec<Value>> {
        let v = self.post(json!({"type": "userFillsByTime", "user": w, "startTime": inicio, "aggregateByTime": true}), 20).await?;
        Ok(v.as_array().cloned().unwrap_or_default())
    }
}

/// Da resposta clearinghouseState: saldo, {moeda: quantidade}, {moeda: valor da posição}. Só perpétuos copiáveis.
fn ler_conta(e: &Value) -> (f64, BTreeMap<String, f64>, BTreeMap<String, f64>) {
    let num = |v: Option<&Value>| -> f64 {
        match v {
            Some(Value::String(s)) => s.parse().unwrap_or(0.0),
            Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
            _ => 0.0,
        }
    };
    let saldo = num(e.pointer("/marginSummary/accountValue"));
    let (mut pos, mut valor) = (BTreeMap::new(), BTreeMap::new());
    for ap in e.get("assetPositions").and_then(Value::as_array).into_iter().flatten() {
        let p = ap.get("position").cloned().unwrap_or(Value::Null);
        let Some(m) = p.get("coin").and_then(Value::as_str) else { continue };
        let q = num(p.get("szi"));
        if q != 0.0 && copiavel_mercado(m) {
            pos.insert(m.to_string(), q);
            valor.insert(m.to_string(), num(p.get("positionValue")).abs());
        }
    }
    (saldo, pos, valor)
}

// ------------------------------------------------------------------ o estado
struct Var {
    def: Variante,
    subs: BTreeMap<String, Sub>,
    curva: Vec<Value>,
    log: Vec<Value>,
    pulos: BTreeMap<String, i64>,
    fora: BTreeMap<String, String>,
}

struct Vista {
    t: i64,
    v: f64,
    pos: BTreeMap<String, f64>,
}

struct Robo {
    raiz: PathBuf,
    api: Arc<Api>,
    precos: HashMap<String, f64>,
    vars: Vec<Var>,
    inicio: i64,
    semente: Value,
    vistas: HashMap<String, Vista>,
    acertar: HashMap<String, HashMap<String, HashSet<String>>>, // carteira → {cópia: moedas a acertar}
    mudancas: Vec<Value>,
    seq: i64,
    no_radar: BTreeMap<String, Value>,
    radar_lido: Option<(SystemTime, u64)>,
    deteccoes: Vec<(i64, f64)>, // (instante, ms entre o negócio dela e a máquina ver a mudança)
    pelo_ws: i64,
    pela_varredura: i64,
    negocios_vistos: i64,
    reconexoes: i64,
    moedas_assinadas: usize,
    voltas: Vec<(i64, i64)>,
}

impl Robo {
    fn novo(raiz: &Path, api: Arc<Api>) -> Robo {
        let vars = variantes().into_iter().map(|def| Var { def, subs: BTreeMap::new(), curva: vec![], log: vec![],
                                                            pulos: BTreeMap::new(), fora: BTreeMap::new() }).collect();
        Robo { raiz: raiz.to_path_buf(), api, precos: HashMap::new(), vars, inicio: agora(), semente: Value::Null,
               vistas: HashMap::new(), acertar: HashMap::new(), mudancas: vec![], seq: 0, no_radar: BTreeMap::new(),
               radar_lido: None, deteccoes: vec![], pelo_ws: 0, pela_varredura: 0, negocios_vistos: 0, reconexoes: 0,
               moedas_assinadas: 0, voltas: vec![] }
    }

    /// Começa do estado da cópia fiel do laboratório (as mesmas subcontas, saldos e posições), como o gêmeo em Python.
    async fn semear(&mut self) {
        let t = agora();
        let lab = ler(&self.raiz.join("lab/dados/copia_estado.json")).unwrap_or(Value::Null);
        let mut sem = json!({"t": t, "ate": null, "de": "zero", "retorno": {}});
        if let (Some(vs), Some(ate)) = (lab.get("variantes").and_then(Value::as_object), lab.get("ate").and_then(Value::as_i64)) {
            for v in &mut self.vars {
                let Some(l) = vs.get(v.def.id) else { continue };
                v.subs = serde_json::from_value(l.get("subs").cloned().unwrap_or(json!({}))).unwrap_or_default();
                v.curva = l.get("curva").and_then(Value::as_array).cloned().unwrap_or_default();
                v.log = l.get("log").and_then(Value::as_array).cloned().unwrap_or_default();
                v.pulos = serde_json::from_value(l.get("pulos").cloned().unwrap_or(json!({}))).unwrap_or_default();
                v.fora = serde_json::from_value(l.get("fora").cloned().unwrap_or(json!({}))).unwrap_or_default();
                sem["retorno"][v.def.id] = resumo(v.subs.values())["retorno"].clone();
            }
            self.inicio = lab.get("inicio").and_then(Value::as_i64).unwrap_or(t);
            sem["ate"] = json!(ate);
            sem["de"] = json!("laboratório");
            // o que cada carteira fez entre a última rodada do laboratório e agora (uma consulta de fills por carteira)
            for w in self.carteiras() {
                match self.api.fills_desde(&w, ate - JANELA_SEMENTE_MS).await {
                    Ok(fills) => {
                        let mut out: HashMap<String, HashSet<String>> = HashMap::new();
                        for v in &self.vars {
                            let Some(sc) = v.subs.get(&w).filter(|s| s.vivo) else { continue };
                            let moedas: HashSet<String> = fills.iter().filter_map(|f| {
                                let c = f.get("coin")?.as_str()?;
                                (copiavel_mercado(c) && f.get("time")?.as_i64()? > sc.ult).then(|| c.to_string())
                            }).collect();
                            if !moedas.is_empty() {
                                out.insert(v.def.id.to_string(), moedas);
                            }
                        }
                        self.acertar.insert(w, out);
                    }
                    Err(e) => eprintln!("sem os fills de {w} para acertar a partida: {e}"),
                }
            }
        }
        self.semente = sem;
    }

    /// As carteiras do radar (saida/relatorio.json): carteira nova ganha subconta, a que saiu é fechada. As mesmas
    /// regras do Python. A regra dos "mercados de terceiros" precisa dos fills guardados pelo radar, que o Rust não
    /// lê: segue o que o gêmeo em Python decidiu (vivo/dados/copia_estado.json, "fora").
    fn carregar_radar(&mut self) {
        let arq = self.raiz.join("saida/relatorio.json");
        let Ok(md) = std::fs::metadata(&arq) else { return };
        let marca = (md.modified().unwrap_or(UNIX_EPOCH), md.len());
        if Some(marca) == self.radar_lido {
            return;
        }
        let Some(rel) = ler(&arq) else { return };
        let Some(cs) = rel.get("carteiras").and_then(Value::as_array).filter(|a| !a.is_empty()) else { return };
        self.radar_lido = Some(marca);
        self.no_radar = cs.iter().filter_map(|c| Some((c.get("carteira")?.as_str()?.to_string(), c.clone()))).collect();
        let py = ler(&self.raiz.join("vivo/dados/copia_estado.json")).unwrap_or(Value::Null);
        let t = agora();
        let precos = self.precos.clone();
        for v in &mut self.vars {
            let py_fora = py.pointer(&format!("/variantes/{}/fora", v.def.id)).and_then(Value::as_object).cloned().unwrap_or_default();
            for (w, c) in &self.no_radar {
                if v.subs.contains_key(w) {
                    continue;
                }
                let (mut ok, mut motivo) = copiavel(c, &v.def);
                if ok {
                    if let Some(m) = py_fora.get(w).and_then(Value::as_str).filter(|m| m.contains("terceiros")) {
                        ok = false;
                        motivo = m.to_string();
                    }
                }
                if !ok {
                    v.fora.insert(w.clone(), motivo);
                    continue;
                }
                v.fora.remove(w);
                v.subs.insert(w.clone(), Sub::nova(w, t, fator_de(c, &v.def)));
            }
            for (w, sc) in v.subs.iter_mut() {
                if sc.vivo && !self.no_radar.contains_key(w) {
                    fechar_tudo(sc, &precos, t, Some(&mut v.log), "saiu do radar");
                    sc.vivo = false;
                    sc.parou = Some("saiu do radar".into());
                    sc.parou_em = Some(t);
                    sc.patrimonio = arred(sc.colateral, 2);
                }
            }
        }
    }

    fn carteiras(&self) -> Vec<String> {
        let mut s: Vec<String> = self.vars.iter().flat_map(|v| v.subs.iter().filter(|(_, sc)| sc.vivo).map(|(w, _)| w.clone()))
            .collect::<HashSet<_>>().into_iter().collect();
        s.sort();
        s
    }

    /// Compara a conta com a última olhada e copia cada mudança na hora (atraso 0, como o gêmeo em Python).
    /// `negocio_t`: quando foi o negócio dela que avisou (para medir o atraso de detecção).
    async fn ver(&mut self, w: &str, conta: &Value, t: i64, negocio_t: Option<i64>) {
        let (saldo, pos, valor) = ler_conta(conta);
        let ant = self.vistas.insert(w.to_string(), Vista { t, v: saldo, pos: pos.clone() });
        let fracao = |m: &str| -> Option<f64> {
            let para = pos.get(m).copied().unwrap_or(0.0);
            if para == 0.0 {
                return Some(0.0);
            }
            if saldo > 0.0 {
                return Some(if para > 0.0 { 1.0 } else { -1.0 } * valor.get(m).copied().unwrap_or(0.0) / saldo);
            }
            None
        };
        // (moeda, de, para, fração, só estas cópias)
        let mut muds: Vec<(String, Option<f64>, f64, Option<f64>, Option<HashSet<String>>)> = vec![];
        match ant {
            None => {
                let mut por_moeda: BTreeMap<String, HashSet<String>> = BTreeMap::new();
                for (nome, moedas) in self.acertar.remove(w).unwrap_or_default() {
                    for m in moedas {
                        por_moeda.entry(m).or_default().insert(nome.clone());
                    }
                }
                for (m, so) in por_moeda {
                    muds.push((m.clone(), None, pos.get(&m).copied().unwrap_or(0.0), fracao(&m), Some(so)));
                }
            }
            Some(a) => {
                let todas: std::collections::BTreeSet<&String> = pos.keys().chain(a.pos.keys()).collect();
                for m in todas {
                    let (de, para) = (a.pos.get(m).copied().unwrap_or(0.0), pos.get(m).copied().unwrap_or(0.0));
                    if !perto(de, para) {
                        muds.push((m.clone(), Some(de), para, fracao(m), None));
                    }
                }
            }
        }
        if muds.is_empty() {
            return;
        }
        if let (Some(nt), Some(_)) = (negocio_t, ant_t(&muds)) {
            self.deteccoes.push((t, (t - nt) as f64));
            self.pelo_ws += 1;
        } else if negocio_t.is_none() && muds.iter().any(|m| m.1.is_some()) {
            self.pela_varredura += 1;
        }
        for (m, de, para, frac, so) in muds {
            self.seq += 1;
            let id = self.seq;
            self.mudancas.push(json!({"id": id, "t": t, "w": w, "moeda": m, "de": de, "para": para,
                "frac": frac.map(|f| arred(f, 6)), "negocio_t": negocio_t,
                "atraso_ms": negocio_t.map(|nt| t - nt), "fonte": if negocio_t.is_some() { "websocket" } else { "varredura" }}));
            let livro = if self.vars.iter().any(|v| v.subs.get(w).map(|s| s.vivo).unwrap_or(false)) {
                self.api.livro(&m).await.ok()
            } else {
                None
            };
            let te = agora();
            let precos = &self.precos;
            for v in &mut self.vars {
                if let Some(so) = &so {
                    if !so.contains(v.def.id) {
                        continue;
                    }
                }
                let Some(sc) = v.subs.get_mut(w).filter(|s| s.vivo) else { continue };
                let n0 = v.log.len();
                if let Some(motivo) = aplicar_item(sc, &m, frac.map(|f| arred(f, 6)), &v.def, precos, livro.as_ref(), te, &mut v.log) {
                    *v.pulos.entry(motivo.to_string()).or_insert(0) += 1;
                }
                if v.log.len() > n0 {
                    if let Some(o) = v.log.last_mut() {
                        o["mud"] = json!(id);
                        o["espera_ms"] = json!(te - t);
                        if let Some(nt) = negocio_t {
                            o["desde_negocio_ms"] = json!(te - nt);
                        }
                    }
                }
                sc.ult = sc.ult.max(t);
                conferir(sc, precos, te, &v.def, Some(&mut v.log));
                let n = v.log.len();
                if n > MAX_LOG {
                    v.log.drain(..n - MAX_LOG);
                }
            }
        }
        let n = self.mudancas.len();
        if n > MAX_MUDANCAS {
            self.mudancas.drain(..n - MAX_MUDANCAS);
        }
    }

    fn proteger(&mut self, t: i64) {
        let precos = &self.precos;
        for v in &mut self.vars {
            for sc in v.subs.values_mut().filter(|s| s.vivo) {
                conferir(sc, precos, t, &v.def, Some(&mut v.log));
            }
        }
    }

    fn ponto_curva(&mut self, t: i64) {
        for v in &mut self.vars {
            if v.subs.is_empty() {
                continue;
            }
            let ultimo = v.curva.last().and_then(|p| p.get(0)).and_then(Value::as_i64).unwrap_or(0);
            if t - ultimo >= PONTO_CURVA_MS {
                let r = resumo(v.subs.values())["retorno"].clone();
                v.curva.push(json!([t, r]));
                // afinar: 1 ponto por minuto nas últimas 3 h, depois 1 a cada 10 min (como o Python)
                let mut out: Vec<Value> = vec![];
                let mut ult_antigo = i64::MIN;
                for p in v.curva.drain(..) {
                    let pt = p.get(0).and_then(Value::as_i64).unwrap_or(0);
                    if pt > t - RECENTE_MS {
                        out.push(p);
                    } else if pt - ult_antigo >= PONTO_ANTIGO_MS {
                        ult_antigo = pt;
                        out.push(p);
                    }
                }
                let n = out.len();
                v.curva = out.into_iter().skip(n.saturating_sub(MAX_CURVA)).collect();
            }
        }
    }

    fn reduzir(curva: &[Value], n: usize) -> Vec<Value> {
        if curva.len() <= n {
            return curva.to_vec();
        }
        let passo = curva.len() as f64 / n as f64;
        let mut out: Vec<Value> = (0..n).map(|i| curva[(i as f64 * passo) as usize].clone()).collect();
        if let Some(u) = curva.last() {
            out.push(u.clone());
        }
        out
    }

    async fn montar_saida(&self, t: i64) -> Value {
        let mut ats: Vec<f64> = self.deteccoes.iter().filter(|(x, _)| *x > t - 24 * HORA).map(|x| x.1).collect();
        let pior = ats.iter().cloned().fold(f64::NAN, f64::max);
        let med = mediana(&mut ats);
        let mut durs: Vec<f64> = self.voltas.iter().map(|x| x.1 as f64).collect();
        let falhas = self.api.falhas.lock().await.iter().filter(|x| **x > t - HORA).count();
        let mut saida = json!({
            "gerado": t, "inicio": self.inicio, "ate": t, "versao": VERSAO, "ao_vivo": true, "motor": "rust",
            "modo": "simulação (sem dinheiro, sem chave)", "taxa": TAXA, "semente": self.semente,
            "maquina": {
                "carteiras_olhadas": self.carteiras().len(), "deteccao": "websocket (negócios de todas as moedas) + varredura REST de 1 min",
                "moedas_assinadas": self.moedas_assinadas, "negocios_vistos": self.negocios_vistos, "reconexoes": self.reconexoes,
                "volta_demora_ms": mediana(&mut durs).map(|x| x.round()),
                "falhas_1h": falhas, "mudancas_1h": self.mudancas.iter().filter(|m| m["t"].as_i64().unwrap_or(0) > t - HORA).count(),
                "mudancas": self.seq, "pelo_websocket": self.pelo_ws, "pela_varredura": self.pela_varredura,
                "atraso_deteccao_ms": med.map(|m| json!({"mediana": m.round(), "pior": pior.round(), "medidas": ats.len()})),
            },
            "variantes": {},
        });
        saida["gerado_txt"] = json!(texto_utc(t));
        for v in &self.vars {
            if v.subs.is_empty() && v.fora.is_empty() {
                continue;
            }
            let mut subs: Vec<Value> = v.subs.iter().map(|(w, sc)| {
                let abertas: Vec<Value> = sc.pos.iter().map(|(m, (q, a))| {
                    let p = self.precos.get(m).copied().unwrap_or(*a);
                    json!({"moeda": m, "lado": if *q > 0.0 {"long"} else {"short"}, "valor": arred(q.abs() * p, 2), "resultado": arred(q * (p - a), 2)})
                }).collect();
                let c = self.no_radar.get(w).cloned().unwrap_or(json!({}));
                json!({"w": w, "apelido": c.get("apelido").cloned().unwrap_or(json!("")), "inicio": sc.inicio,
                       "retorno": arred(sc.patrimonio / sc.capital - 1.0, 5), "patrimonio": sc.patrimonio, "vivo": sc.vivo,
                       "parou": sc.parou, "parou_em": sc.parou_em, "ordens": sc.ordens, "taxas": arred(sc.taxas, 2),
                       "fator": arred(sc.fator, 3), "expo_max": arred(sc.expo_max, 2), "abertas": abertas,
                       "classe": c.get("classe_nome").cloned().unwrap_or(json!("")),
                       "tipo": c.pointer("/operador/rotulo").cloned().unwrap_or(json!("")),
                       "duracao_min": c.pointer("/geral/duracao_mediana_min").cloned().unwrap_or(Value::Null)})
            }).collect();
            subs.sort_by(|a, b| b["retorno"].as_f64().partial_cmp(&a["retorno"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
            let antigos: Vec<Value> = v.curva.iter().filter(|p| p[0].as_i64().unwrap_or(0) <= t - RECENTE_MS).cloned().collect();
            let mut curva = Self::reduzir(&antigos, 300);
            curva.extend(v.curva.iter().filter(|p| p[0].as_i64().unwrap_or(0) > t - RECENTE_MS).cloned());
            let mut r = resumo(v.subs.values());
            let o = r.as_object_mut().unwrap();
            o.insert("nome".into(), json!(v.def.nome));
            o.insert("regras".into(), v.def.regras());
            o.insert("curva".into(), json!(curva));
            o.insert("subcontas".into(), json!(subs));
            o.insert("ordens_recentes".into(), json!(v.log.iter().rev().take(150).rev().cloned().collect::<Vec<_>>()));
            o.insert("pulos".into(), json!(v.pulos));
            o.insert("na_fila".into(), json!(0));
            o.insert("fora".into(), json!(v.fora.iter().map(|(w, m)| json!({"w": w, "motivo": m})).collect::<Vec<_>>()));
            saida["variantes"][v.def.id] = r;
        }
        saida
    }

    fn estado(&self) -> Value {
        let mut vs = serde_json::Map::new();
        for v in &self.vars {
            vs.insert(v.def.id.into(), json!({"subs": v.subs, "curva": v.curva, "log": v.log, "pulos": v.pulos, "fora": v.fora}));
        }
        json!({"versao": VERSAO, "inicio": self.inicio, "semente": self.semente, "variantes": vs, "seq": self.seq,
               "mudancas": self.mudancas,
               "vistas": self.vistas.iter().map(|(w, x)| (w.clone(), json!({"t": x.t, "v": arred(x.v, 2), "pos": x.pos}))).collect::<serde_json::Map<_, _>>()})
    }

    /// Volta de onde parou (mesma versão); senão, parte do laboratório.
    async fn retomar_ou_semear(&mut self) {
        if let Some(e) = ler(&self.raiz.join("vivo/dados/copia_rs_estado.json")).filter(|e| e["versao"].as_i64() == Some(VERSAO)) {
            for v in &mut self.vars {
                let Some(x) = e.pointer(&format!("/variantes/{}", v.def.id)) else { continue };
                v.subs = serde_json::from_value(x["subs"].clone()).unwrap_or_default();
                v.curva = x["curva"].as_array().cloned().unwrap_or_default();
                v.log = x["log"].as_array().cloned().unwrap_or_default();
                v.pulos = serde_json::from_value(x["pulos"].clone()).unwrap_or_default();
                v.fora = serde_json::from_value(x["fora"].clone()).unwrap_or_default();
            }
            self.inicio = e["inicio"].as_i64().unwrap_or(agora());
            self.semente = e["semente"].clone();
            self.seq = e["seq"].as_i64().unwrap_or(0);
            self.mudancas = e["mudancas"].as_array().cloned().unwrap_or_default();
            if let Some(vis) = e["vistas"].as_object() {
                for (w, x) in vis {
                    self.vistas.insert(w.clone(), Vista { t: x["t"].as_i64().unwrap_or(0), v: x["v"].as_f64().unwrap_or(0.0),
                        pos: serde_json::from_value(x["pos"].clone()).unwrap_or_default() });
                }
            }
            eprintln!("retomei o estado salvo ({} mudanças já vistas)", self.seq);
        } else {
            self.semear().await;
            eprintln!("parti do laboratório: {}", self.semente);
        }
    }

    async fn gravar(&self) {
        let t = agora();
        let s = self.montar_saida(t).await;
        if let Err(e) = gravar(&self.raiz.join("vivo/gemeo/saida/copia_rs.json"), &s) {
            eprintln!("não gravei a saída: {e}");
        }
        if let Err(e) = gravar(&self.raiz.join("vivo/dados/copia_rs_estado.json"), &self.estado()) {
            eprintln!("não gravei o estado: {e}");
        }
    }
}

fn ant_t(muds: &[(String, Option<f64>, f64, Option<f64>, Option<HashSet<String>>)]) -> Option<()> {
    muds.iter().any(|m| m.1.is_some()).then_some(())
}

// ------------------------------------------------------------------ o WebSocket: negócios de todas as moedas
enum Aviso {
    Negocio { w: String, t: i64 },
    Mids(HashMap<String, f64>),
    Reconectou,
}

async fn ouvir(moedas: Vec<String>, seguidas: Arc<Mutex<HashSet<String>>>, tx: tokio::sync::mpsc::UnboundedSender<Aviso>,
               negocios: Arc<std::sync::atomic::AtomicI64>) {
    loop {
        match tokio_tungstenite::connect_async(WS).await {
            Ok((ws, _)) => {
                let (mut envia, mut recebe) = ws.split();
                let mut ok = envia.send(Message::Text(json!({"method": "subscribe", "subscription": {"type": "allMids"}}).to_string().into())).await.is_ok();
                for m in &moedas {
                    if !ok {
                        break;
                    }
                    ok = envia.send(Message::Text(json!({"method": "subscribe", "subscription": {"type": "trades", "coin": m}}).to_string().into())).await.is_ok();
                }
                let mut ping = tokio::time::interval(Duration::from_secs(30));
                while ok {
                    tokio::select! {
                        _ = ping.tick() => { if envia.send(Message::Text(json!({"method": "ping"}).to_string().into())).await.is_err() { break; } }
                        msg = recebe.next() => {
                            let Some(Ok(msg)) = msg else { break };
                            let Message::Text(txt) = msg else { continue };
                            let Ok(v) = serde_json::from_str::<Value>(&txt) else { continue };
                            match v.get("channel").and_then(Value::as_str) {
                                Some("trades") => {
                                    let seg = seguidas.lock().await;
                                    for tr in v["data"].as_array().into_iter().flatten() {
                                        negocios.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                        let t = tr["time"].as_i64().unwrap_or_else(agora);
                                        for u in tr["users"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                                            let u = u.to_lowercase();
                                            if seg.contains(&u) {
                                                let _ = tx.send(Aviso::Negocio { w: u, t });
                                            }
                                        }
                                    }
                                }
                                Some("allMids") => {
                                    if let Some(m) = v.pointer("/data/mids").and_then(Value::as_object) {
                                        let mids = m.iter().filter_map(|(k, x)| Some((k.clone(), x.as_str()?.parse().ok()?))).collect();
                                        let _ = tx.send(Aviso::Mids(mids));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            Err(e) => eprintln!("WebSocket não conectou: {e}"),
        }
        let _ = tx.send(Aviso::Reconectou);
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

// ------------------------------------------------------------------ o laço principal
async fn rodar(raiz: PathBuf, minutos: Option<u64>) -> Result<()> {
    let api = Arc::new(Api::new(std::env::var("RS_PESO_TETO").ok().and_then(|x| x.parse().ok()).unwrap_or(300)));
    let mut r = Robo::novo(&raiz, api.clone());
    let mids = api.mids().await.context("sem os preços da Hyperliquid")?;
    r.precos = mids.as_object().map(|m| m.iter().filter_map(|(k, x)| Some((k.clone(), x.as_str()?.parse().ok()?))).collect()).unwrap_or_default();
    r.retomar_ou_semear().await;
    r.carregar_radar();
    let moedas = api.moedas().await.context("sem a lista de moedas")?;
    r.moedas_assinadas = moedas.len();
    let seguidas = Arc::new(Mutex::new(r.carteiras().into_iter().map(|w| w.to_lowercase()).collect::<HashSet<_>>()));
    let negocios = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(ouvir(moedas, seguidas.clone(), tx, negocios.clone()));
    eprintln!("copia-rs: {} carteiras, {} moedas assinadas", r.carteiras().len(), r.moedas_assinadas);

    let fim = minutos.map(|m| Instant::now() + Duration::from_secs(m * 60));
    let mut pendentes: HashMap<String, (Instant, i64)> = HashMap::new(); // carteira → (quando viu, 1º negócio)
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let (mut ult_varredura, mut ult_gravar, mut ult_radar, mut ult_proteger) = (0i64, agora(), agora(), 0i64);
    let mut parar = Box::pin(async {
        #[cfg(unix)]
        {
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
            tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
        }
        #[cfg(not(unix))]
        tokio::signal::ctrl_c().await.ok();
    });
    loop {
        tokio::select! {
            _ = &mut parar => break,
            av = rx.recv() => match av {
                Some(Aviso::Negocio { w, t }) => { pendentes.entry(w).or_insert((Instant::now(), t)); }
                Some(Aviso::Mids(m)) => { r.precos.extend(m); }
                Some(Aviso::Reconectou) => { r.reconexoes += 1; }
                None => break,
            },
            _ = tick.tick() => {
                let t0 = agora();
                // as carteiras que apareceram num negócio: consulta a conta e copia
                let prontas: Vec<(String, i64)> = pendentes.iter()
                    .filter(|(_, (q, _))| q.elapsed() >= Duration::from_millis(ESPERA_MS)).map(|(w, (_, t))| (w.clone(), *t)).collect();
                for (w, nt) in prontas {
                    pendentes.remove(&w);
                    if let Ok(conta) = api.estado(&w).await {
                        r.ver(&w, &conta, agora(), Some(nt)).await;
                    }
                }
                // varredura: todas as carteiras a cada minuto (pega o que o WebSocket deixou passar)
                if t0 - ult_varredura >= VARREDURA_MS {
                    ult_varredura = t0;
                    for w in r.carteiras() {
                        if let Ok(conta) = api.estado(&w).await {
                            r.ver(&w, &conta, agora(), None).await;
                        }
                    }
                }
                if t0 - ult_proteger >= 1000 {
                    ult_proteger = t0;
                    r.proteger(t0);
                    r.ponto_curva(t0);
                }
                if t0 - ult_radar >= 30_000 {
                    ult_radar = t0;
                    r.carregar_radar();
                    *seguidas.lock().await = r.carteiras().into_iter().map(|w| w.to_lowercase()).collect();
                }
                let dur = agora() - t0;
                if dur > 5 {
                    r.voltas.push((t0, dur));
                    let corte = t0 - HORA;
                    r.voltas.retain(|x| x.0 > corte);
                }
                if t0 - ult_gravar >= GRAVAR_MS {
                    ult_gravar = t0;
                    r.negocios_vistos = negocios.load(std::sync::atomic::Ordering::Relaxed);
                    r.gravar().await;
                }
                if fim.map(|f| Instant::now() >= f).unwrap_or(false) {
                    break;
                }
            }
        }
    }
    r.negocios_vistos = negocios.load(std::sync::atomic::Ordering::Relaxed);
    r.gravar().await;
    let s = r.montar_saida(agora()).await;
    println!("{}", serde_json::to_string(&json!({"maquina": s["maquina"],
        "retorno": s["variantes"].as_object().map(|o| o.iter().map(|(k, v)| (k.clone(), v["retorno"].clone())).collect::<serde_json::Map<_,_>>())}))?);
    Ok(())
}

// ------------------------------------------------------------------ conferir: os mesmos cenários do Python
/// Lê [{var, sub, precos, passos: [{tipo: "aplicar"|"conferir"|"fechar", moeda, frac, livro, t}]}] e devolve, para
/// cada cenário, a subconta no fim, o log e os pulos. O vivo/rs/conferir.py faz o mesmo com o Python e compara.
fn conferir_cenarios() -> Result<()> {
    let entrada: Value = serde_json::from_reader(std::io::stdin())?;
    let vars: HashMap<&str, Variante> = variantes().into_iter().map(|v| (v.id, v)).collect();
    let mut saida = vec![];
    for c in entrada.as_array().ok_or_else(|| anyhow!("esperava uma lista"))? {
        let var = vars.get(c["var"].as_str().unwrap_or("")).ok_or_else(|| anyhow!("variante?"))?;
        let mut sc: Sub = serde_json::from_value(c["sub"].clone())?;
        let mut log = vec![];
        let mut pulos: Vec<Value> = vec![];
        for p in c["passos"].as_array().into_iter().flatten() {
            let precos: BTreeMap<String, f64> = serde_json::from_value(p["precos"].clone())?;
            let t = p["t"].as_i64().unwrap_or(0);
            match p["tipo"].as_str() {
                Some("aplicar") => {
                    let livro: Option<[Vec<(f64, f64)>; 2]> = serde_json::from_value(p["livro"].clone()).ok();
                    let r = aplicar_item(&mut sc, p["moeda"].as_str().unwrap_or(""), p["frac"].as_f64(), var, &precos, livro.as_ref(), t, &mut log);
                    pulos.push(json!(r));
                }
                Some("conferir") => conferir(&mut sc, &precos, t, var, Some(&mut log)),
                Some("fechar") => fechar_tudo(&mut sc, &precos, t, Some(&mut log), "saiu do radar"),
                _ => {}
            }
        }
        saida.push(json!({"sub": sc, "log": log, "pulos": pulos}));
    }
    println!("{}", serde_json::to_string(&saida)?);
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("conferir") {
        return conferir_cenarios();
    }
    let mut raiz = std::env::current_dir()?;
    let mut minutos = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--raiz" => { raiz = PathBuf::from(&args[i + 1]); i += 1; }
            "--minutos" => { minutos = args[i + 1].parse().ok(); i += 1; }
            outro => return Err(anyhow!("opção desconhecida: {outro}")),
        }
        i += 1;
    }
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(rodar(raiz, minutos))
}
