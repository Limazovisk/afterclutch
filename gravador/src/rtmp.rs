//! RTMP, a língua em que Twitch, Kick e YouTube recebem a live. Só o lado de quem envia.

use crate::tls::Tls;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

const PEDACO: usize = 4096;

/// Para onde a live vai. O nome é a chave do canal: não tem `Debug`, para nunca parar em um registro.
pub struct Destino {
    pub seguro: bool,
    pub servidor: String,
    pub porta: u16,
    pub app: String,
    pub nome: String,
    pub conferir: bool,
}

pub enum Falha {
    /// Não chegou ao servidor.
    Rede(String),
    /// O servidor atendeu e não quis a live: em geral, a chave.
    Recusada(String),
    Caiu(String),
}

trait Canal: Read + Write + Send {}
impl<T: Read + Write + Send> Canal for T {}

#[derive(Default, Clone)]
struct Recado {
    ms: u32,
    tamanho: usize,
    tipo: u8,
    fluxo: u32,
    longo: bool,
    corpo: Vec<u8>,
}

pub struct Rtmp {
    canal: Box<dyn Canal>,
    pub tcp: TcpStream,
    entrada: Vec<u8>,
    pedaco: usize,
    abertos: HashMap<u32, Recado>,
    fluxo: u32,
    recebidos: u32,
    avisados: u32,
    janela: u32,
}

impl Rtmp {
    /// Conecta e deixa o servidor pronto para receber imagem e som.
    pub fn abrir(d: &Destino, guardar: impl FnOnce(TcpStream)) -> Result<Self, Falha> {
        let mut r = Self::conectar(d, guardar)?;
        r.publicar(&d.nome)?;
        Ok(r)
    }

    /// Só a conversa inicial: a chave ainda não foi enviada.
    fn conectar(d: &Destino, guardar: impl FnOnce(TcpStream)) -> Result<Self, Falha> {
        let rede = |e: io::Error| Falha::Rede(e.to_string());
        let mut tcp = Err(io::Error::other("endereço não encontrado"));
        for a in (d.servidor.as_str(), d.porta).to_socket_addrs().map_err(rede)? {
            tcp = TcpStream::connect_timeout(&a, Duration::from_secs(5));
            if tcp.is_ok() {
                break;
            }
        }
        let tcp = tcp.map_err(rede)?;
        let ajustar = || {
            tcp.set_nodelay(true)?;
            tcp.set_read_timeout(Some(Duration::from_secs(8)))?;
            tcp.set_write_timeout(Some(Duration::from_secs(10)))?;
            Ok((tcp.try_clone()?, tcp.try_clone()?))
        };
        let (a, b) = ajustar().map_err(rede)?;
        guardar(a);
        let canal: Box<dyn Canal> = if d.seguro { Box::new(Tls::novo(b, &d.servidor, d.conferir).map_err(rede)?) } else { Box::new(b) };
        let mut r = Self {
            canal, tcp, entrada: Vec::new(), pedaco: 128, abertos: HashMap::new(), fluxo: 0, recebidos: 0, avisados: 0, janela: 2_500_000,
        };
        r.cumprimentar().map_err(rede)?;
        let url = format!("{}://{}:{}/{}", if d.seguro { "rtmps" } else { "rtmp" }, d.servidor, d.porta, d.app);
        r.enviar(2, 1, 0, 0, &(PEDACO as u32).to_be_bytes()).map_err(rede)?;
        r.pedir(0, &[json!("connect"), json!(1), json!({"app": d.app, "type": "nonprivate", "flashVer": "FMLE/3.0 (compatible; AfterClutch)", "tcUrl": url})]).map_err(rede)?;
        r.esperar(|c| c[0] == "_result" && c[1] == 1.0)?;
        Ok(r)
    }

    fn publicar(&mut self, nome: &str) -> Result<(), Falha> {
        let rede = |e: io::Error| Falha::Rede(e.to_string());
        self.pedir(0, &[json!("releaseStream"), json!(2), Value::Null, json!(nome)]).map_err(rede)?;
        self.pedir(0, &[json!("FCPublish"), json!(3), Value::Null, json!(nome)]).map_err(rede)?;
        self.pedir(0, &[json!("createStream"), json!(4), Value::Null]).map_err(rede)?;
        let c = self.esperar(|c| c[0] == "_result" && c[1] == 4.0)?;
        self.fluxo = c.get(3).and_then(Value::as_f64).unwrap_or(1.0) as u32;
        self.pedir(self.fluxo, &[json!("publish"), json!(5), Value::Null, json!(nome), json!("live")]).map_err(rede)?;
        self.esperar(|c| c[0] == "onStatus" && c.get(3).is_some_and(|i| i["code"] == "NetStream.Publish.Start"))?;
        Ok(())
    }

    fn cumprimentar(&mut self) -> io::Result<()> {
        let mut c = vec![0u8; 1537];
        c[0] = 3;
        let mut x = crate::clock::now() as u64 | 1;
        for b in &mut c[9..] {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
        self.canal.write_all(&c)?;
        let mut s = vec![0u8; 1537];
        self.canal.read_exact(&mut s)?;
        self.canal.write_all(&s[1..])?;
        self.canal.read_exact(&mut s[1..])
    }

    fn pedir(&mut self, fluxo: u32, v: &[Value]) -> io::Result<()> {
        let mut b = Vec::new();
        v.iter().for_each(|v| amf(v, &mut b));
        self.enviar(3, 20, fluxo, 0, &b)
    }

    fn enviar(&mut self, linha: u8, tipo: u8, fluxo: u32, ms: u32, corpo: &[u8]) -> io::Result<()> {
        let b = pedacos(linha, tipo, fluxo, ms, corpo);
        self.canal.write_all(&b)
    }

    /// Imagem (9), som (8) ou descrição (18), no mesmo formato do FLV.
    pub fn midia(&mut self, tipo: u8, ms: u32, corpo: &[u8]) -> io::Result<()> {
        self.enviar(if tipo == 8 { 4 } else { 6 }, tipo, self.fluxo, ms, corpo)
    }

    pub fn descrever(&mut self, itens: Value) -> io::Result<()> {
        let mut b = Vec::new();
        [json!("@setDataFrame"), json!("onMetaData"), itens].iter().for_each(|v| amf(v, &mut b));
        self.midia(18, 0, &b)
    }

    fn esperar(&mut self, serve: impl Fn(&[Value]) -> bool) -> Result<Vec<Value>, Falha> {
        let limite = Instant::now() + Duration::from_secs(10);
        while Instant::now() < limite {
            while let Some(c) = self.comando().map_err(|e| Falha::Rede(e.to_string()))? {
                // `releaseStream` e `FCPublish` são cortesia: há servidor que não os conhece e responde com erro.
                if c.len() > 1 && c[0] == "_error" && (c[1] == 2.0 || c[1] == 3.0) {
                    continue;
                }
                if let Some(m) = recusa(&c) {
                    return Err(Falha::Recusada(m));
                }
                if c.len() > 1 && serve(&c) {
                    return Ok(c);
                }
            }
            match self.chegou() {
                Ok(0) => return Err(Falha::Recusada("o servidor desligou".into())),
                Ok(_) => {}
                Err(e) if matches!(e.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted) => {
                    return Err(Falha::Recusada("o servidor desligou".into()));
                }
                Err(e) => return Err(Falha::Rede(e.to_string())),
            }
        }
        Err(Falha::Rede("o servidor não respondeu".into()))
    }

    fn chegou(&mut self) -> io::Result<usize> {
        let mut b = [0u8; 8192];
        let n = self.canal.read(&mut b)?;
        self.entrada.extend_from_slice(&b[..n]);
        self.recebidos = self.recebidos.wrapping_add(n as u32);
        Ok(n)
    }

    /// Durante a live: responde ao servidor sem esperar por ele. Erro quando ele encerra.
    pub fn atender(&mut self) -> io::Result<()> {
        self.tcp.set_nonblocking(true)?;
        let r = self.chegou();
        self.tcp.set_nonblocking(false)?;
        match r {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(e),
        }
        if self.recebidos.wrapping_sub(self.avisados) > self.janela / 2 {
            self.avisados = self.recebidos;
            self.enviar(2, 3, 0, 0, &self.recebidos.to_be_bytes())?;
        }
        while let Some(c) = self.comando()? {
            if let Some(m) = recusa(&c) {
                return Err(io::Error::other(m));
            }
        }
        Ok(())
    }

    /// O próximo comando que já chegou inteiro. Os recados de serviço são tratados aqui mesmo.
    fn comando(&mut self) -> io::Result<Option<Vec<Value>>> {
        while let Some(usado) = juntar(&self.entrada, self.pedaco, &mut self.abertos) {
            let (n, pronto) = usado;
            self.entrada.drain(..n);
            let Some(r) = pronto else { continue };
            let numero = |i: usize| r.corpo.get(i..i + 4).map_or(0, |b| u32::from_be_bytes(b.try_into().unwrap()));
            match r.tipo {
                1 => self.pedaco = (numero(0) as usize).clamp(1, 1 << 24),
                5 => self.janela = numero(0).max(1000),
                6 => self.enviar(2, 5, 0, 0, &numero(0).to_be_bytes())?,
                4 if r.corpo.starts_with(&[0, 6]) => self.enviar(2, 4, 0, 0, &[&[0, 7], &r.corpo[2..]].concat())?,
                20 => return Ok(Some(ler_amf(&r.corpo))),
                _ => {}
            }
        }
        Ok(None)
    }

    pub fn despedir(mut self, nome: &str) {
        let _ = self.pedir(0, &[json!("FCUnpublish"), json!(6), Value::Null, json!(nome)]);
        let _ = self.pedir(0, &[json!("deleteStream"), json!(7), Value::Null, json!(self.fluxo)]);
        let _ = self.tcp.shutdown(Shutdown::Write);
    }
}

fn recusa(c: &[Value]) -> Option<String> {
    let i = c.iter().find(|v| v["level"] == "error" || v["code"].as_str().is_some_and(|c| c.ends_with("Rejected") || c.ends_with("BadName")));
    (c.first().is_some_and(|c| c == "_error") || i.is_some())
        .then(|| i.map_or("recusada".into(), |i| format!("{} {}", i["code"].as_str().unwrap_or(""), i["description"].as_str().unwrap_or(""))))
}

fn pedacos(linha: u8, tipo: u8, fluxo: u32, ms: u32, corpo: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(corpo.len() + 32 + corpo.len() / PEDACO * 5);
    let longo = ms >= 0xff_ffff;
    b.push(linha);
    b.extend(&ms.min(0xff_ffff).to_be_bytes()[1..]);
    b.extend(&(corpo.len() as u32).to_be_bytes()[1..]);
    b.push(tipo);
    b.extend(fluxo.to_le_bytes());
    for (i, p) in corpo.chunks(PEDACO).enumerate() {
        if i > 0 {
            b.push(0xc0 | linha);
        }
        if longo {
            b.extend(ms.to_be_bytes());
        }
        b.extend_from_slice(p);
    }
    b
}

/// Lê um pedaço da entrada. Devolve quanto usou e o recado, se ele ficou completo.
fn juntar(b: &[u8], maximo: usize, abertos: &mut HashMap<u32, Recado>) -> Option<(usize, Option<Recado>)> {
    let formato = b.first()? >> 6;
    let (linha, mut i) = match b[0] & 63 {
        0 => (*b.get(1)? as u32 + 64, 2),
        1 => (*b.get(1)? as u32 + *b.get(2)? as u32 * 256 + 64, 3),
        n => (n as u32, 1),
    };
    let mut r = abertos.get(&linha).cloned().unwrap_or_default();
    let h = b.get(i..i + [11, 7, 3, 0][formato as usize])?;
    i += h.len();
    let tres = |k: usize| u32::from_be_bytes([0, h[k], h[k + 1], h[k + 2]]);
    if formato < 3 {
        r.longo = tres(0) == 0xff_ffff;
        r.ms = tres(0);
    }
    if formato < 2 {
        (r.tamanho, r.tipo) = (tres(3) as usize, h[6]);
    }
    if formato == 0 {
        r.fluxo = u32::from_le_bytes(h[7..11].try_into().unwrap());
    }
    if r.longo {
        r.ms = u32::from_be_bytes(b.get(i..i + 4)?.try_into().unwrap());
        i += 4;
    }
    let n = (r.tamanho - r.corpo.len().min(r.tamanho)).min(maximo);
    r.corpo.extend_from_slice(b.get(i..i + n)?);
    let pronto = (r.corpo.len() >= r.tamanho).then(|| Recado { corpo: std::mem::take(&mut r.corpo), ..r.clone() });
    abertos.insert(linha, r);
    Some((i + n, pronto))
}

fn amf(v: &Value, b: &mut Vec<u8>) {
    let texto = |s: &str, b: &mut Vec<u8>| {
        b.extend((s.len() as u16).to_be_bytes());
        b.extend(s.as_bytes());
    };
    match v {
        Value::Number(n) => {
            b.push(0);
            b.extend(n.as_f64().unwrap_or(0.0).to_be_bytes());
        }
        Value::Bool(x) => b.extend([1, *x as u8]),
        Value::String(s) => {
            b.push(2);
            texto(s, b);
        }
        Value::Object(o) => {
            b.push(3);
            for (k, v) in o {
                texto(k, b);
                amf(v, b);
            }
            b.extend([0, 0, 9]);
        }
        _ => b.push(5),
    }
}

fn ler_amf(b: &[u8]) -> Vec<Value> {
    fn texto<'a>(b: &mut &'a [u8]) -> Option<&'a [u8]> {
        let n = u16::from_be_bytes(b.get(..2)?.try_into().ok()?) as usize;
        let t = b.get(2..2 + n)?;
        *b = &b[2 + n..];
        Some(t)
    }
    fn um(b: &mut &[u8], fundo: u32) -> Option<Value> {
        let tipo = *b.first()?;
        *b = &b[1..];
        Some(match tipo {
            0 => {
                let n = f64::from_be_bytes(b.get(..8)?.try_into().ok()?);
                *b = &b[8..];
                json!(n)
            }
            1 => {
                let v = *b.first()? != 0;
                *b = &b[1..];
                json!(v)
            }
            2 => json!(String::from_utf8_lossy(texto(b)?)),
            3 | 8 if fundo < 8 => {
                if tipo == 8 {
                    *b = b.get(4..)?;
                }
                let mut o = Map::new();
                loop {
                    let k = String::from_utf8_lossy(texto(b)?).into_owned();
                    if k.is_empty() && b.first() == Some(&9) {
                        *b = &b[1..];
                        break Value::Object(o);
                    }
                    o.insert(k, um(b, fundo + 1)?);
                }
            }
            5 | 6 => Value::Null,
            _ => return None,
        })
    }
    let mut b = b;
    std::iter::from_fn(|| um(&mut b, 0)).collect()
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn ida_e_volta_em_pedacos() {
        for (ms, n) in [(5, 10), (5, 4096), (77, 9000), (0xff_ffff, 9000), (20_000_000, 4097)] {
            let corpo: Vec<u8> = (0..n).map(|i| i as u8).collect();
            let b = pedacos(6, 9, 1, ms, &corpo);
            let (mut i, mut abertos, mut achou) = (0, HashMap::new(), None);
            // Faltando qualquer byte, o último pedaço espera.
            assert!(juntar(&b[..b.len().min(4000) - 1], PEDACO, &mut HashMap::new()).is_none());
            while let Some((usado, r)) = juntar(&b[i..], PEDACO, &mut abertos) {
                i += usado;
                achou = r.or(achou);
            }
            let r = achou.unwrap();
            assert_eq!((i, r.ms, r.tipo, r.fluxo, r.corpo == corpo), (b.len(), ms, 9, 1, true));
        }
    }

    /// Fala com as três de verdade até a hora de mandar a chave, e para ali.
    #[test]
    #[ignore]
    fn plataformas_atendem() {
        for p in crate::live::Plataforma::TODAS {
            match Rtmp::conectar(&p.destino("", false).unwrap(), |_| {}) {
                Ok(_) => println!("{} atendeu", p.id()),
                Err(Falha::Rede(e) | Falha::Recusada(e) | Falha::Caiu(e)) => panic!("{}: {e}", p.id()),
            }
        }
    }

    #[test]
    fn comandos() {
        let v = [json!("onStatus"), json!(0.0), Value::Null, json!({"level": "error", "code": "NetStream.Publish.BadName", "description": "x"})];
        let mut b = Vec::new();
        v.iter().for_each(|v| amf(v, &mut b));
        let c = ler_amf(&b);
        assert_eq!(c, v);
        assert_eq!(recusa(&c).unwrap(), "NetStream.Publish.BadName x");
        assert!(recusa(&[json!("_result"), json!(1.0), Value::Null, json!({"level": "status", "code": "NetConnection.Connect.Success"})]).is_none());
        // Lixo da rede não derruba o programa.
        for n in 0..b.len() {
            ler_amf(&b[..n]);
        }
        ler_amf(&[3; 5000]);
    }
}
