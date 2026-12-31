//! Transmissão ao vivo. Por enquanto, só o teste de conexão, que não coloca o canal no ar.
//! A captura comprime a mesma imagem do clipe uma segunda vez, na taxa da live; aqui os pacotes de imagem e
//! a faixa "Tudo" ganham o tempo da live e seguem por RTMP (`rtmp.rs`), direto deste programa.

use crate::clock::{self, SECOND};
use crate::mux;
use crate::ring::Packet;
use crate::rt::Mutex;
pub use crate::rtmp::Falha;
use crate::rtmp::{Destino, Rtmp};
use serde_json::json;
use std::collections::VecDeque;
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Com a internet lenta, a fila passa disto e o que está nela é jogado fora: melhor pular do que atrasar.
const FILA: i64 = 3 * SECOND;
/// O servidor da Twitch que encaminha para o mais próximo (https://ingest.twitch.tv/ingests).
const TWITCH: &str = "ingest.global-contribute.live-video.net";

enum Item {
    Cabeca(Vec<u8>),
    Imagem(Packet),
    Som(Packet),
}

pub struct Live {
    pub altura: u32,
    pub bitrate: u32,
    destino: Destino,
    fila: Mutex<VecDeque<Item>>,
    /// Depois de pular um trecho, só volta em um quadro inteiro.
    esperar_inteiro: AtomicBool,
    tcp: Mutex<Option<TcpStream>>,
    /// Quando o servidor aceitou a live.
    pub no_ar: Mutex<Option<Instant>>,
    pub quadros: AtomicU64,
    pub bytes: AtomicU64,
    /// O maior tempo que um quadro esperou para sair, em milissegundos.
    pub espera: AtomicU64,
    pub pulados: AtomicU64,
    /// Quadros que a placa de vídeo não teve tempo de comprimir.
    pub perdidos: AtomicU64,
}

/// Só no teste, `CORTA_LIVE=rtmp://127.0.0.1:<porta>/...` ou `rtmps://`: um servidor neste PC, nunca fora.
fn local(e: &str) -> Option<Destino> {
    let (seguro, r) = e.strip_prefix("rtmps://").map(|r| (true, r)).or_else(|| e.strip_prefix("rtmp://").map(|r| (false, r)))?;
    let (porta, resto) = r.strip_prefix("127.0.0.1:")?.split_once('/')?;
    let (app, nome) = resto.split_once('/')?;
    Some(Destino { seguro, servidor: "127.0.0.1".into(), porta: porta.parse().ok()?, app: app.into(), nome: nome.into(), conferir: false })
}

pub fn de_mentira() -> Option<Destino> {
    if !cfg!(debug_assertions) {
        return None;
    }
    local(&std::env::var("CORTA_LIVE").ok()?)
}

/// O teste da Twitch: ela recebe e mede, mas o canal não aparece ao vivo.
/// https://dev.twitch.tv/docs/video-broadcast/
pub fn teste_na_twitch(chave: &str) -> Destino {
    Destino { seguro: true, servidor: TWITCH.into(), porta: 443, app: "app".into(), nome: format!("{chave}?bandwidthtest=true"), conferir: true }
}

impl Live {
    /// A live da gravação. Só existe no teste, até o botão de entrar ao vivo ficar pronto.
    pub fn de_teste() -> Option<Arc<Self>> {
        let altura = std::env::var("CORTA_LIVE_ALTURA").ok().and_then(|a| a.parse().ok()).unwrap_or(1080);
        Some(Arc::new(Self::nova(de_mentira()?, altura)))
    }

    pub fn nova(destino: Destino, altura: u32) -> Self {
        Self {
            altura,
            // Com os 160 mil do som, fecha os 6000 kbps que a Twitch aceita.
            bitrate: if altura > 720 { 5_840_000 } else { 4_340_000 },
            destino,
            fila: Mutex::default(),
            esperar_inteiro: AtomicBool::new(true),
            tcp: Mutex::default(),
            no_ar: Mutex::default(),
            quadros: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            espera: AtomicU64::new(0),
            pulados: AtomicU64::new(0),
            perdidos: AtomicU64::new(0),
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

    pub fn som(&self, p: Packet) {
        self.fila.lock().push_back(Item::Som(p));
    }

    /// Envia até `parar`. Se a conexão cair, espera um pouco e liga de novo.
    pub fn run(&self, com_som: bool, parar: &AtomicBool) {
        let mut espera = 1;
        while !parar.load(Relaxed) {
            let inicio = Instant::now();
            match self.conexao(com_som, parar) {
                Ok(()) => return,
                Err(Falha::Rede(e) | Falha::Recusada(e) | Falha::Caiu(e)) => {
                    log!("live: a conexao caiu depois de {:.1} s: {}", inicio.elapsed().as_secs_f32(), self.sem_chave(&e))
                }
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

    /// O servidor pode repetir a chave na resposta: ela não vai para o registro.
    pub fn sem_chave(&self, t: &str) -> String {
        let chave = self.destino.nome.split('?').next().unwrap_or("");
        if chave.is_empty() { t.into() } else { t.replace(chave, "***") }
    }

    /// Uma conexão, do começo ao fim. Termina bem só quando mandam parar.
    pub fn conexao(&self, com_som: bool, parar: &AtomicBool) -> Result<(), Falha> {
        let mut r = Rtmp::abrir(&self.destino, |t| *self.tcp.lock() = Some(t))?;
        *self.no_ar.lock() = Some(Instant::now());
        // O que ficou parado antes de conectar não interessa mais.
        let mut cabeca = None;
        {
            let mut f = self.fila.lock();
            f.retain(|i| matches!(i, Item::Cabeca(_)));
            self.esperar_inteiro.store(true, Relaxed);
        }
        let fim = self.enviar(&mut r, com_som, parar, &mut cabeca);
        // Uma conexão nova precisa dela outra vez.
        if let Some(c) = cabeca {
            self.fila.lock().push_front(Item::Cabeca(c));
        }
        // Com `parar`, um envio preso é cortado por `encerrar`: não é queda.
        if fim.is_err() && !parar.load(Relaxed) {
            *self.no_ar.lock() = None;
            return fim.map_err(|e| Falha::Caiu(e.to_string()));
        }
        r.despedir(&self.destino.nome);
        Ok(())
    }

    fn enviar(&self, r: &mut Rtmp, com_som: bool, parar: &AtomicBool, cabeca: &mut Option<Vec<u8>>) -> std::io::Result<()> {
        let mut m = Montagem { com_som, ..Default::default() };
        let (mut quadros, mut bytes, mut aviso) = (0, 0, Instant::now());
        while !parar.load(Relaxed) {
            r.atender()?;
            let Some(item) = self.fila.lock().pop_front() else {
                std::thread::sleep(Duration::from_millis(4));
                continue;
            };
            m.prontas.clear();
            let mut saiu = None;
            match item {
                Item::Cabeca(b) => *cabeca = Some(b),
                Item::Imagem(p) => {
                    if m.imagem(&p, cabeca.as_deref()) {
                        r.descrever(json!({
                            "width": self.altura * 16 / 9, "height": self.altura, "framerate": 60, "videocodecid": 7, "videodatarate": self.bitrate / 1000,
                            "audiocodecid": 10, "audiosamplerate": 48000, "audiosamplesize": 16, "stereo": true, "encoder": "AfterClutch",
                        }))?;
                        log!("live: no ar, tempo zero em {}", agora_ms() - (clock::now() - p.pts) / 10_000);
                    }
                    saiu = Some(p.pts);
                }
                Item::Som(p) => m.som(&p),
            }
            for (tipo, ms, corpo) in &m.prontas {
                r.midia(*tipo, *ms, corpo)?;
                bytes += corpo.len() as u64;
                self.bytes.fetch_add(corpo.len() as u64, Relaxed);
            }
            if let Some(pts) = saiu {
                quadros += 1;
                self.quadros.fetch_add(1, Relaxed);
                self.espera.fetch_max(((clock::now() - pts) / 10_000).max(0) as u64, Relaxed);
            }
            if aviso.elapsed() > Duration::from_secs(5) {
                let s = aviso.elapsed().as_secs_f32();
                log!("live: {:.1} quadros/s, {:.0} kbps, {} na fila, {} pulados", quadros as f32 / s, bytes as f32 / s / 125.0, self.fila.lock().len(), self.pulados.load(Relaxed));
                (quadros, bytes, aviso) = (0, 0, Instant::now());
            }
        }
        Ok(())
    }

    /// Depois de mandar parar: dá um tempo para a despedida e corta o que estiver preso na rede.
    pub fn encerrar(self: &Arc<Self>) {
        let l = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1000));
            if let Some(t) = l.tcp.lock().take() {
                let _ = t.shutdown(Shutdown::Both);
            }
        });
    }
}

fn agora_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// Põe cada pacote no tempo da live, em milissegundos, no formato que o RTMP pede.
#[derive(Default)]
struct Montagem {
    /// Tipo, tempo e conteúdo.
    prontas: Vec<(u8, u32, Vec<u8>)>,
    com_som: bool,
    /// O primeiro quadro inteiro. O som de antes dele fica de fora.
    zero: Option<i64>,
    enviada: Option<(Vec<u8>, Vec<u8>)>,
}

impl Montagem {
    fn etiqueta(&mut self, tipo: u8, ms: u32, partes: &[&[u8]]) {
        self.prontas.push((tipo, ms, partes.concat()));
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

    #[test]
    fn endereco_de_mentira_so_neste_pc() {
        assert!(local("rtmp://127.0.0.1:19350/app/teste").is_some_and(|d| !d.seguro && d.app == "app" && d.nome == "teste"));
        for e in ["rtmp://live.twitch.tv/app/x", "rtmp://127.0.0.1/a/b", "rtmp://127.0.0.1:80@fora.com/app/x", "rtmp://127.0.0.1.fora.com:80/a/b"] {
            assert!(local(e).is_none(), "{e}");
        }
        let d = teste_na_twitch("live_1_a");
        assert!(d.seguro && d.conferir && d.nome == "live_1_a?bandwidthtest=true");
        assert_eq!(Live::nova(d, 720).sem_chave("erro em live_1_a?x"), "erro em ***?x");
    }

    #[test]
    fn imagem_e_som_no_mesmo_tempo() {
        let cabeca = [0, 0, 0, 1, 0x67, 0x64, 0, 0x2a, 5, 0, 0, 0, 1, 0x68, 6];
        let mut f = Montagem { com_som: true, ..Default::default() };
        let som = |ms: i64| Packet { pts: ms * 10_000, key: true, data: vec![1, 2] };
        f.som(&som(990));
        assert!(f.imagem(&quadro(1000, true), Some(&cabeca)));
        f.som(&som(995));
        f.som(&som(1021));
        assert!(!f.imagem(&quadro(1016, false), Some(&cabeca)));
        assert!(!f.imagem(&quadro(1000 + 20_000_000, true), Some(&cabeca)));
        let t = &f.prontas;
        // Cabeçalhos uma vez só, e o som de antes da imagem fica de fora.
        assert_eq!(t.iter().map(|t| (t.0, t.1)).collect::<Vec<_>>(), [(9, 0), (8, 0), (9, 0), (8, 21), (9, 16), (9, 20_000_000)]);
        assert_eq!(t[0].2, [0x17, 0, 0, 0, 0, 1, 0x64, 0, 0x2a, 0xff, 0xe1, 0, 5, 0x67, 0x64, 0, 0x2a, 5, 1, 0, 2, 0x68, 6]);
        assert_eq!(t[2].2, [0x17, 1, 0, 0, 0, 0, 0, 0, 3, 0x65, 9, 9]);
        assert_eq!(t[4].2[0], 0x27);
    }

    #[test]
    fn internet_lenta_pula_e_volta_em_quadro_inteiro() {
        let l = Live::nova(teste_na_twitch(""), 1080);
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
