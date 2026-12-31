//! Transmissão ao vivo. PROTÓTIPO: só na versão de teste e só para um servidor neste PC.
//! A captura comprime a mesma imagem do clipe uma segunda vez, na taxa da live; aqui os pacotes de imagem e
//! a faixa "Tudo" viram FLV, que o FFmpeg repassa por RTMP sem comprimir de novo.

use crate::clock::{self, SECOND};
use crate::mux;
use crate::ring::Packet;
use crate::rt::Mutex;
use std::collections::VecDeque;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Com a internet lenta, a fila passa disto e o que está nela é jogado fora: melhor pular do que atrasar.
const FILA: i64 = 3 * SECOND;

enum Item {
    Cabeca(Vec<u8>),
    Imagem(Packet),
    Som(Packet),
}

pub struct Live {
    pub altura: u32,
    pub bitrate: u32,
    endereco: String,
    fila: Mutex<VecDeque<Item>>,
    /// Depois de pular um trecho, só volta em um quadro inteiro.
    esperar_inteiro: AtomicBool,
    filho: Mutex<Option<Child>>,
    pub pulados: AtomicU64,
}

/// Só neste PC: o protótipo não transmite para fora.
fn permitido(e: &str) -> bool {
    e.strip_prefix("rtmp://127.0.0.1:").is_some_and(|r| r.split('/').next().is_some_and(|p| p.parse::<u16>().is_ok()))
}

impl Live {
    /// `CORTA_LIVE=rtmp://127.0.0.1:<porta>/...` liga a live de teste; `CORTA_LIVE_ALTURA`, 1080 ou 720.
    pub fn de_teste() -> Option<Arc<Self>> {
        if !cfg!(debug_assertions) {
            return None;
        }
        let endereco = std::env::var("CORTA_LIVE").ok()?;
        if !permitido(&endereco) {
            log!("live: endereco recusado, o prototipo so transmite para este PC");
            return None;
        }
        let altura = std::env::var("CORTA_LIVE_ALTURA").ok().and_then(|a| a.parse().ok()).unwrap_or(1080);
        let bitrate = if altura > 720 { 6_000_000 } else { 4_500_000 };
        Some(Arc::new(Self::nova(endereco, altura, bitrate)))
    }

    fn nova(endereco: String, altura: u32, bitrate: u32) -> Self {
        Self {
            altura,
            bitrate,
            endereco,
            fila: Mutex::default(),
            esperar_inteiro: AtomicBool::new(true),
            filho: Mutex::default(),
            pulados: AtomicU64::new(0),
        }
    }

    /// SPS e PPS do codificador.
    pub fn cabeca(&self, b: Vec<u8>) {
        self.fila.lock().push_back(Item::Cabeca(b));
    }

    pub fn imagem(&self, p: Packet) {
        let mut f = self.fila.lock();
        let velho = f.iter().find_map(|i| if let Item::Imagem(v) = i { Some(v.pts) } else { None });
        if velho.is_some_and(|v| p.pts - v > FILA) {
            self.pulados.fetch_add(f.iter().filter(|i| matches!(i, Item::Imagem(_))).count() as u64, Relaxed);
            f.retain(|i| matches!(i, Item::Cabeca(_)));
            self.esperar_inteiro.store(true, Relaxed);
        }
        if self.esperar_inteiro.load(Relaxed) {
            if !p.key {
                self.pulados.fetch_add(1, Relaxed);
                return;
            }
            self.esperar_inteiro.store(false, Relaxed);
        }
        f.push_back(Item::Imagem(p));
    }

    pub fn som(&self, p: &Packet) {
        self.fila.lock().push_back(Item::Som(Packet { pts: p.pts, key: true, data: p.data.clone() }));
    }

    fn abrir(&self) -> std::io::Result<Child> {
        let relato = std::fs::File::create(crate::ajustes::pasta().join("live.log"))?;
        Command::new("ffmpeg")
            .creation_flags(0x0800_0000)
            .args(["-hide_banner", "-loglevel", "warning", "-nostats"])
            // O começo do FLV já traz tudo: não espera para adivinhar o formato.
            .args(["-probesize", "2000000", "-analyzeduration", "500000", "-f", "flv", "-i", "pipe:0"])
            .args(["-c", "copy", "-flush_packets", "1", "-flvflags", "no_duration_filesize", "-rw_timeout", "10000000", "-f", "flv"])
            .arg(&self.endereco)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(relato)
            .spawn()
    }

    /// Envia até `parar`. Se a conexão cair, espera um pouco e liga de novo.
    pub fn run(&self, com_som: bool, parar: &AtomicBool) {
        let mut cabeca = None;
        let mut espera = 1;
        while !parar.load(Relaxed) {
            let inicio = Instant::now();
            match self.conexao(com_som, parar, &mut cabeca) {
                Ok(()) => return,
                Err(e) => log!("live: a conexao caiu depois de {:.1} s: {e}", inicio.elapsed().as_secs_f32()),
            }
            if inicio.elapsed() > Duration::from_secs(20) {
                espera = 1;
            }
            let volta = Instant::now() + Duration::from_secs(espera);
            while Instant::now() < volta && !parar.load(Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
            }
            espera = (espera * 2).min(8);
        }
    }

    fn conexao(&self, com_som: bool, parar: &AtomicBool, cabeca: &mut Option<Vec<u8>>) -> std::io::Result<()> {
        let mut filho = self.abrir()?;
        let mut saida = filho.stdin.take().unwrap();
        *self.filho.lock() = Some(filho);
        // O que ficou parado durante a queda não interessa mais.
        {
            let mut f = self.fila.lock();
            f.retain(|i| matches!(i, Item::Cabeca(_)));
            self.esperar_inteiro.store(true, Relaxed);
        }
        let mut flv = Flv::novo(com_som);
        let r = (|| {
            saida.write_all(&flv.buf)?;
            let (mut quadros, mut bytes, mut aviso) = (0u64, 0u64, Instant::now());
            while !parar.load(Relaxed) {
                let Some(item) = self.fila.lock().pop_front() else {
                    if self.filho.lock().as_mut().is_none_or(|f| !matches!(f.try_wait(), Ok(None))) {
                        return Err(std::io::Error::other("o FFmpeg fechou"));
                    }
                    std::thread::sleep(Duration::from_millis(4));
                    continue;
                };
                flv.buf.clear();
                match item {
                    Item::Cabeca(b) => *cabeca = Some(b),
                    Item::Imagem(p) => {
                        if flv.imagem(&p, cabeca.as_deref()) {
                            let atras = (clock::now() - p.pts) / 10_000;
                            log!("live: no ar, tempo zero em {}", agora_ms() - atras);
                        }
                        quadros += 1;
                    }
                    Item::Som(p) => flv.som(&p),
                }
                bytes += flv.buf.len() as u64;
                saida.write_all(&flv.buf)?;
                if aviso.elapsed() > Duration::from_secs(5) {
                    let s = aviso.elapsed().as_secs_f32();
                    log!("live: {:.1} quadros/s, {:.0} kbps, {} na fila, {} pulados", quadros as f32 / s, bytes as f32 / s / 125.0, self.fila.lock().len(), self.pulados.load(Relaxed));
                    (quadros, bytes, aviso) = (0, 0, Instant::now());
                }
            }
            Ok(())
        })();
        drop(saida);
        self.fechar(if r.is_ok() { 1500 } else { 0 });
        r
    }

    /// Dá um tempo para o FFmpeg se despedir do servidor e encerra.
    pub fn fechar(&self, ms: u64) {
        let limite = Instant::now() + Duration::from_millis(ms);
        loop {
            let mut f = self.filho.lock();
            let Some(c) = f.as_mut() else { return };
            if !matches!(c.try_wait(), Ok(None)) || Instant::now() >= limite {
                let _ = c.kill();
                let _ = c.wait();
                *f = None;
                return;
            }
            drop(f);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn agora_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// Monta o FLV: um cabeçalho e, para cada pacote, uma etiqueta com o tempo em milissegundos.
struct Flv {
    buf: Vec<u8>,
    com_som: bool,
    /// O primeiro quadro inteiro. O som de antes dele fica de fora.
    zero: Option<i64>,
    enviada: Option<(Vec<u8>, Vec<u8>)>,
}

impl Flv {
    fn novo(com_som: bool) -> Self {
        let buf = [b"FLV\x01".as_slice(), &[if com_som { 5 } else { 1 }, 0, 0, 0, 9, 0, 0, 0, 0]].concat();
        Self { buf, com_som, zero: None, enviada: None }
    }

    fn etiqueta(&mut self, tipo: u8, ms: u32, partes: &[&[u8]]) {
        let n: usize = partes.iter().map(|p| p.len()).sum();
        self.buf.push(tipo);
        self.buf.extend(&(n as u32).to_be_bytes()[1..]);
        self.buf.extend(&ms.to_be_bytes()[1..]);
        self.buf.extend([(ms >> 24) as u8, 0, 0, 0]);
        partes.iter().for_each(|p| self.buf.extend_from_slice(p));
        self.buf.extend((n as u32 + 11).to_be_bytes());
    }

    fn ms(&self, pts: i64) -> Option<u32> {
        self.zero.filter(|z| pts >= *z).map(|z| ((pts - z) / 10_000) as u32)
    }

    /// Verdadeiro no quadro que abre a live.
    fn imagem(&mut self, p: &Packet, cabeca: Option<&[u8]>) -> bool {
        if p.key {
            if let Some(c) = mux::find_param_sets([p.data.as_slice()].into_iter().chain(cabeca)) {
                if self.enviada.as_ref() != Some(&c) {
                    let ms = self.ms(p.pts).unwrap_or(0);
                    let (s, q) = &c;
                    let (ns, nq) = ((s.len() as u16).to_be_bytes(), (q.len() as u16).to_be_bytes());
                    self.etiqueta(9, ms, &[&[0x17, 0, 0, 0, 0, 1, s[1], s[2], s[3], 0xff, 0xe1], &ns, s, &[1], &nq, q]);
                    if self.com_som && self.enviada.is_none() {
                        // AAC-LC, 48 kHz, estéreo.
                        self.etiqueta(8, ms, &[&[0xaf, 0, 0x11, 0x90]]);
                    }
                    self.enviada = Some(c);
                }
            }
        }
        if self.enviada.is_none() {
            return false;
        }
        let abre = self.zero.is_none();
        self.zero.get_or_insert(p.pts);
        let Some(ms) = self.ms(p.pts) else { return false };
        let dados = mux::avcc(&p.data);
        self.etiqueta(9, ms, &[&[if p.key { 0x17 } else { 0x27 }, 1, 0, 0, 0], &dados]);
        abre
    }

    fn som(&mut self, p: &Packet) {
        if let Some(ms) = self.ms(p.pts).filter(|_| self.com_som) {
            self.etiqueta(8, ms, &[&[0xaf, 1], &p.data]);
        }
    }
}

#[cfg(test)]
mod testes {
    use super::*;

    fn quadro(ms: i64, key: bool) -> Packet {
        let nal: &[u8] = if key { &[0, 0, 0, 1, 0x65, 9, 9] } else { &[0, 0, 0, 1, 0x41, 7] };
        Packet { pts: ms * 10_000, key, data: nal.to_vec() }
    }

    /// Tipo, tempo e conteúdo de cada etiqueta.
    fn ler(b: &[u8]) -> Vec<(u8, u32, Vec<u8>)> {
        let (mut i, mut r) = (0, vec![]);
        while i < b.len() {
            let n = u32::from_be_bytes([0, b[i + 1], b[i + 2], b[i + 3]]) as usize;
            r.push((b[i], u32::from_be_bytes([b[i + 7], b[i + 4], b[i + 5], b[i + 6]]), b[i + 11..i + 11 + n].to_vec()));
            assert_eq!(b[i + 11 + n..i + 15 + n], (n as u32 + 11).to_be_bytes());
            i += n + 15;
        }
        r
    }

    #[test]
    fn so_transmite_para_este_pc() {
        assert!(permitido("rtmp://127.0.0.1:19350/app/teste"));
        for e in ["rtmp://live.twitch.tv/app/x", "rtmps://127.0.0.1:1/a", "rtmp://127.0.0.1:80@fora.com/app", "rtmp://127.0.0.1.fora.com:80/a"] {
            assert!(!permitido(e), "{e}");
        }
    }

    #[test]
    fn imagem_e_som_no_mesmo_tempo() {
        let cabeca = [0, 0, 0, 1, 0x67, 0x64, 0, 0x2a, 5, 0, 0, 0, 1, 0x68, 6];
        let mut f = Flv::novo(true);
        assert_eq!(f.buf, b"FLV\x01\x05\0\0\0\x09\0\0\0\0");
        f.buf.clear();
        let som = |ms: i64| Packet { pts: ms * 10_000, key: true, data: vec![1, 2] };
        f.som(&som(990));
        assert!(f.imagem(&quadro(1000, true), Some(&cabeca)));
        f.som(&som(995));
        f.som(&som(1021));
        assert!(!f.imagem(&quadro(1016, false), Some(&cabeca)));
        assert!(!f.imagem(&quadro(1000 + 20_000_000, true), Some(&cabeca)));
        let t = ler(&f.buf);
        // Cabeçalhos uma vez só, e o som de antes da imagem fica de fora.
        assert_eq!(t.iter().map(|t| (t.0, t.1)).collect::<Vec<_>>(), [(9, 0), (8, 0), (9, 0), (8, 21), (9, 16), (9, 20_000_000)]);
        assert_eq!(t[0].2, [0x17, 0, 0, 0, 0, 1, 0x64, 0, 0x2a, 0xff, 0xe1, 0, 5, 0x67, 0x64, 0, 0x2a, 5, 1, 0, 2, 0x68, 6]);
        assert_eq!(t[2].2, [0x17, 1, 0, 0, 0, 0, 0, 0, 3, 0x65, 9, 9]);
        assert_eq!(t[4].2[0], 0x27);
    }

    #[test]
    fn internet_lenta_pula_e_volta_em_quadro_inteiro() {
        let l = Live::nova(String::new(), 1080, 1);
        l.cabeca(vec![1]);
        for n in 0..500 {
            l.imagem(quadro(n * 16, n % 120 == 0));
        }
        let f = l.fila.lock();
        let v: Vec<_> = f.iter().filter_map(|i| if let Item::Imagem(p) = i { Some((p.pts, p.key)) } else { None }).collect();
        assert!(v[0].1 && v.last().unwrap().0 - v[0].0 <= FILA && matches!(f[0], Item::Cabeca(_)));
        assert_eq!(v.len() as u64 + l.pulados.load(Relaxed), 500);
    }
}
