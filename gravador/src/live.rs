//! Transmissão ao vivo. A captura comprime a mesma imagem do clipe uma segunda vez, na taxa da live; aqui os
//! pacotes de imagem e a faixa "Tudo" ganham o tempo da live e seguem por RTMP (`rtmp.rs`), direto deste programa.
//!
//! A mesma imagem comprimida vai para cada canal escolhido. Cada um é uma `Saida`, com fila e conexão próprias: um
//! que cai, demora ou recusa não mexe nos outros.
//!
//! A live não depende da gravação: ela só lê o que a gravação entrega. Quando para de chegar imagem do jogo
//! (a pessoa saiu dele, ele fechou, a gravação recomeçou), entra a tela "Já volto", sem som nenhum.

use crate::clock::{self, SECOND};
use crate::mux;
use crate::ring::Packet;
use crate::rt::Mutex;
pub use crate::rtmp::Falha;
pub use crate::rtmp::Destino;
use crate::rtmp::Rtmp;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Com a internet lenta, a fila passa disto e o que está nela é jogado fora: melhor pular do que atrasar.
const FILA: i64 = 3 * SECOND;

/// Onde a live aparece.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Plataforma {
    Twitch,
    Kick,
    YouTube,
}

impl Plataforma {
    pub const TODAS: [Self; 3] = [Self::Twitch, Self::Kick, Self::YouTube];

    pub fn de(id: &str) -> Option<Self> {
        Self::TODAS.into_iter().find(|p| p.id() == id)
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Twitch => "twitch",
            Self::Kick => "kick",
            Self::YouTube => "youtube",
        }
    }

    fn com_artigo(self) -> &'static str {
        match self {
            Self::Twitch => "A Twitch",
            Self::Kick => "O Kick",
            Self::YouTube => "O YouTube",
        }
    }

    /// Onde a pessoa pega a chave.
    pub fn painel(self) -> &'static str {
        match self {
            Self::Twitch => "https://dashboard.twitch.tv/settings/stream",
            Self::Kick => "https://dashboard.kick.com/stream",
            Self::YouTube => "https://www.youtube.com/livestreaming",
        }
    }

    /// Twitch: o que encaminha para o mais próximo (https://ingest.twitch.tv/ingests).
    /// Kick: o da ajuda deles (https://help.kick.com/en/articles/7066931); a pessoa pode colar outro.
    /// YouTube: o que o OBS usa.
    pub fn servidor(self) -> &'static str {
        match self {
            Self::Twitch => "ingest.global-contribute.live-video.net",
            Self::Kick => "fa723fc1b171.global-contribute.live-video.net",
            Self::YouTube => "a.rtmps.youtube.com",
        }
    }

    /// Imagem e som juntos. A Twitch aceita até 6000 kbps e o Kick até 8000. O YouTube pede de 6000 a 17000 em 1080p60.
    fn taxa(self, altura: u32) -> u32 {
        match (self, altura > 720) {
            (Self::YouTube, true) => 9_000_000,
            (Self::YouTube, false) | (_, true) => 6_000_000,
            _ => 4_500_000,
        }
    }

    /// `guardado` é a chave e, no Kick, o servidor na linha de baixo. No ensaio, a plataforma recebe e mede, mas o canal
    /// não aparece ao vivo. Só a Twitch tem isso (https://dev.twitch.tv/docs/video-broadcast/): nas outras, não há destino.
    pub fn destino(self, guardado: &str, ensaio: bool) -> Option<Destino> {
        let (chave, servidor) = guardado.split_once('\n').unwrap_or((guardado, self.servidor()));
        if ensaio && self != Self::Twitch {
            return None;
        }
        Some(Destino {
            seguro: true,
            servidor: servidor.into(),
            porta: 443,
            app: if self == Self::YouTube { "live2" } else { "app" }.into(),
            nome: if ensaio { format!("{chave}?bandwidthtest=true") } else { chave.into() },
            conferir: true,
        })
    }
}

/// Sem imagem do jogo por este tempo, entra o "Já volto".
const SUMIU: i64 = SECOND / 2;
/// O silêncio que completa o som fica este tanto atrás da imagem, para o som de verdade ter tempo de chegar.
const ATRASO_DO_SOM: i64 = 4 * SECOND / 10;
/// Um pacote de som.
const PACOTE: i64 = 1024 * SECOND / 48_000;
/// Depois de cair, tenta voltar por este tempo.
const DESISTE: Duration = Duration::from_secs(300);

enum Item {
    /// O segundo é o cabeçalho do codificador que fez o quadro. Só vai nos quadros inteiros.
    Imagem(Arc<Packet>, Option<Arc<Vec<u8>>>),
    Som(Arc<Packet>),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Fonte {
    Jogo,
    Volto,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Fase {
    Conectando,
    NoAr,
    Religando,
    /// Vazio quando a pessoa encerrou.
    Fim(&'static str),
}

#[derive(Default)]
struct Mesa {
    /// De quem é a imagem que está indo ao ar.
    ativa: Option<Fonte>,
    cabecas: [Option<Arc<Vec<u8>>>; 2],
    ultimo: i64,
}

pub struct Live {
    /// Largura e altura. Todas as fontes entregam neste tamanho.
    pub tamanho: (u32, u32),
    pub fps: u32,
    pub bitrate: u32,
    pub ensaio: bool,
    saidas: Mutex<Vec<Arc<Saida>>>,
    /// Como terminou o último canal. Vazio quando a pessoa encerrou.
    fim: Mutex<&'static str>,
    mesa: Mutex<Mesa>,
    /// Quando o último quadro do jogo entrou no codificador.
    pub visto: AtomicI64,
    /// O jogo não está na frente: nada dele entra na live, nem o som.
    pub fora: AtomicBool,
    pub parar: AtomicBool,
    pub mudo: AtomicBool,
    /// Um pacote de som sem som nenhum.
    silencio: Vec<u8>,
    /// Quadros que a placa de vídeo não teve tempo de comprimir.
    pub perdidos: AtomicU64,
}

/// Um canal que recebe a live.
pub struct Saida {
    pub plataforma: Plataforma,
    destino: Destino,
    fila: Mutex<VecDeque<Item>>,
    fase: Mutex<Fase>,
    parar: AtomicBool,
    /// Depois de pular um trecho, só volta em um quadro inteiro.
    esperar_inteiro: AtomicBool,
    tcp: Mutex<Option<TcpStream>>,
    /// Quando o servidor aceitou a live, e quando ela entrou no ar pela primeira vez.
    pub no_ar: Mutex<Option<Instant>>,
    comeco: Mutex<Option<Instant>>,
    pub quadros: AtomicU64,
    pub bytes: AtomicU64,
    /// Kbps dos últimos segundos.
    kbps: AtomicU64,
    /// O maior tempo que um quadro esperou para sair, em milissegundos.
    pub espera: AtomicU64,
    pub pulados: AtomicU64,
}

impl Saida {
    fn nova(plataforma: Plataforma, destino: Destino) -> Arc<Self> {
        Arc::new(Self {
            plataforma,
            destino,
            fila: Mutex::default(),
            fase: Mutex::new(Fase::Conectando),
            parar: AtomicBool::new(false),
            esperar_inteiro: AtomicBool::new(true),
            tcp: Mutex::default(),
            no_ar: Mutex::default(),
            comeco: Mutex::default(),
            quadros: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            kbps: AtomicU64::new(0),
            espera: AtomicU64::new(0),
            pulados: AtomicU64::new(0),
        })
    }

    fn acabou(&self) -> bool {
        matches!(*self.fase.lock(), Fase::Fim(_))
    }

    fn imagem(&self, p: Arc<Packet>, cabeca: Option<Arc<Vec<u8>>>) {
        let mut f = self.fila.lock();
        let velho = f.iter().find_map(|i| if let Item::Imagem(v, _) = i { Some(v.pts) } else { None });
        if velho.is_some_and(|v| p.pts - v > FILA) {
            self.pulados.fetch_add(f.iter().filter(|i| matches!(i, Item::Imagem(..))).count() as u64, Relaxed);
            f.clear();
            self.esperar_inteiro.store(true, Relaxed);
        }
        if self.esperar_inteiro.load(Relaxed) {
            if !p.key {
                self.pulados.fetch_add(1, Relaxed);
                return;
            }
            self.esperar_inteiro.store(false, Relaxed);
        }
        f.push_back(Item::Imagem(p, cabeca));
    }

    /// O servidor pode repetir a chave na resposta: ela não vai para o registro.
    pub fn sem_chave(&self, t: &str) -> String {
        let chave = self.destino.nome.split('?').next().unwrap_or("");
        if chave.is_empty() { t.into() } else { t.replace(chave, "***") }
    }

    /// Manda parar, dá um tempo para a despedida e corta o que estiver preso na rede.
    pub fn encerrar(self: &Arc<Self>) {
        self.parar.store(true, Relaxed);
        let s = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1000));
            if let Some(t) = s.tcp.lock().take() {
                let _ = t.shutdown(Shutdown::Both);
            }
        });
    }
}

/// A live de agora. A captura e o som olham aqui a cada quadro.
static AGORA: Mutex<Option<Arc<Live>>> = Mutex::new(None);

pub fn atual() -> Option<Arc<Live>> {
    AGORA.lock().clone()
}

/// Só no teste, `CORTA_LIVE=rtmp://127.0.0.1:<porta>/...` ou `rtmps://`: um servidor neste PC, nunca fora.
/// Três endereços separados por `;` valem para Twitch, Kick e YouTube, nessa ordem; um só vale para todas.
fn local(e: &str) -> Option<Destino> {
    let (seguro, r) = e.strip_prefix("rtmps://").map(|r| (true, r)).or_else(|| e.strip_prefix("rtmp://").map(|r| (false, r)))?;
    let (porta, resto) = r.strip_prefix("127.0.0.1:")?.split_once('/')?;
    let (app, nome) = resto.split_once('/')?;
    Some(Destino { seguro, servidor: "127.0.0.1".into(), porta: porta.parse().ok()?, app: app.into(), nome: nome.into(), conferir: false })
}

pub fn de_mentira(p: Plataforma) -> Option<Destino> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let todos = std::env::var("CORTA_LIVE").ok()?;
    local(todos.split(';').nth(p as usize).unwrap_or(&todos))
}

impl Live {
    /// Põe a live no ar em linhas próprias. Ela segue até `encerrar`, com ou sem jogo aberto.
    pub fn comecar(self: &Arc<Self>) {
        *AGORA.lock() = Some(self.clone());
        let l = self.clone();
        std::thread::spawn(move || crate::capture::ja_volto(&l));
        for s in self.saidas() {
            self.ligar(s);
        }
    }

    fn ligar(self: &Arc<Self>, s: Arc<Saida>) {
        let l = self.clone();
        std::thread::spawn(move || {
            let motivo = l.correr(&s);
            log!("live: {} encerrada, {} quadros, {} pulados, {} perdidos na placa", s.plataforma.id(), s.quadros.load(Relaxed), s.pulados.load(Relaxed), l.perdidos.load(Relaxed));
            l.terminou(&s, motivo);
        });
    }

    /// A live acaba junto com o último canal.
    fn terminou(self: &Arc<Self>, s: &Saida, motivo: &'static str) {
        let todas = self.saidas.lock();
        *s.fase.lock() = Fase::Fim(motivo);
        if todas.iter().all(|x| x.acabou()) {
            *self.fim.lock() = motivo;
            self.parar.store(true, Relaxed);
            let mut a = AGORA.lock();
            if a.as_ref().is_some_and(|x| Arc::ptr_eq(x, self)) {
                *a = None;
            }
        }
    }

    pub fn saidas(&self) -> Vec<Arc<Saida>> {
        self.saidas.lock().clone()
    }

    /// Mais um canal no meio da live, ou de novo um que tinha saído. Falso se ele já está nela ou se ela acabou.
    pub fn juntar(self: &Arc<Self>, p: Plataforma, destino: Destino) -> bool {
        let s = Saida::nova(p, destino);
        {
            let mut todas = self.saidas.lock();
            if self.parar.load(Relaxed) || self.ensaio || todas.iter().any(|x| x.plataforma == p && !x.acabou()) {
                return false;
            }
            todas.retain(|x| x.plataforma != p);
            todas.push(s.clone());
        }
        self.ligar(s);
        true
    }

    /// Tira um canal do ar. Os outros continuam.
    pub fn tirar(&self, p: Plataforma) {
        if let Some(s) = self.saidas().iter().find(|s| s.plataforma == p) {
            s.encerrar();
        }
    }

    pub fn encerrar(&self) {
        // Com a lista presa, nenhum canal entra depois da ordem de parar.
        let todas = self.saidas.lock();
        self.parar.store(true, Relaxed);
        todas.iter().for_each(|s| s.encerrar());
    }

    /// A mesma imagem vai para todos: vale a menor taxa recomendada entre eles.
    pub fn nova(destinos: Vec<(Plataforma, Destino)>, ensaio: bool, tamanho: (u32, u32), fps: u32) -> Self {
        let taxa = destinos.iter().map(|(p, _)| p.taxa(tamanho.1)).min().unwrap_or(6_000_000);
        Self {
            tamanho,
            fps,
            bitrate: taxa - crate::audio::SOM_DA_LIVE,
            ensaio,
            saidas: Mutex::new(destinos.into_iter().map(|(p, d)| Saida::nova(p, d)).collect()),
            fim: Mutex::new(""),
            mesa: Mutex::default(),
            visto: AtomicI64::new(clock::now()),
            fora: AtomicBool::new(false),
            parar: AtomicBool::new(false),
            mudo: AtomicBool::new(false),
            silencio: crate::audio::silencio().unwrap_or_default(),
            perdidos: AtomicU64::new(0),
        }
    }

    /// Imagem e som juntos, em kbps. Zero: o recomendado para os canais escolhidos.
    pub fn com_taxa(mut self, kbps: u32) -> Self {
        if kbps > 0 {
            self.bitrate = kbps.clamp(1_000, 30_000) * 1000 - crate::audio::SOM_DA_LIVE;
        }
        self
    }

    /// SPS e PPS do codificador.
    pub fn cabeca(&self, fonte: Fonte, b: Vec<u8>) {
        self.mesa.lock().cabecas[fonte as usize] = Some(Arc::new(b));
    }

    /// Falta imagem do jogo?
    pub fn sumiu(&self) -> bool {
        self.fora.load(Relaxed) || clock::now() - self.visto.load(Relaxed) > SUMIU
    }

    pub fn volto(&self) -> bool {
        self.mesa.lock().ativa == Some(Fonte::Volto)
    }

    /// Uma fonte só assume em um quadro inteiro; até ele chegar, a outra continua.
    pub fn imagem(&self, fonte: Fonte, mut p: Packet) {
        let cabeca = {
            let mut m = self.mesa.lock();
            if m.ativa != Some(fonte) {
                if !p.key || (fonte == Fonte::Volto && !self.sumiu()) {
                    return;
                }
                log!("live: agora mostra {fonte:?}");
                m.ativa = Some(fonte);
            }
            // Cada codificador tem o seu atraso: na troca, o tempo não pode andar para trás.
            p.pts = p.pts.max(m.ultimo + SECOND / 1000);
            m.ultimo = p.pts;
            m.cabecas[fonte as usize].clone().filter(|_| p.key)
        };
        let p = Arc::new(p);
        for s in self.saidas.lock().iter().filter(|s| !s.acabou()) {
            s.imagem(p.clone(), cabeca.clone());
        }
    }

    /// Fora do jogo nada do som vai ao ar, desde o primeiro instante.
    pub fn som(&self, p: Packet) {
        if !self.sumiu() && !self.volto() {
            let p = Arc::new(p);
            for s in self.saidas.lock().iter().filter(|s| !s.acabou()) {
                s.fila.lock().push_back(Item::Som(p.clone()));
            }
        }
    }

    /// Avisa dentro do jogo. Com mais de um canal, diz qual deles e se os outros continuam.
    fn avisar(&self, s: &Saida, so: (&str, &str), entre: (&str, &str), ok: bool) {
        let outras = self.saidas();
        let outra_no_ar = outras.iter().any(|x| x.plataforma != s.plataforma && *x.fase.lock() == Fase::NoAr);
        if outra_no_ar {
            crate::notificacao::mostrar(&format!("{} {}", s.plataforma.com_artigo(), entre.0), entre.1, ok);
        } else {
            crate::notificacao::mostrar(so.0, so.1, ok);
        }
    }

    /// Envia até mandarem parar e diz por que terminou. Depois de ter entrado no ar, uma queda faz ligar de novo.
    fn correr(&self, s: &Saida) -> &'static str {
        let (mut espera, mut caiu): (u64, Option<Instant>) = (1, None);
        loop {
            let inicio = Instant::now();
            let r = self.conexao(s, &s.parar);
            let durou = s.no_ar.lock().take().map_or(Duration::ZERO, |t| t.elapsed());
            let (motivo, texto) = match r {
                Ok(()) => return "",
                Err(Falha::Rede(e)) => ("rede", e),
                Err(Falha::Recusada(e)) => ("recusada", e),
                // Aceitou e desligou logo, na primeira vez: é o que acontece com uma chave errada.
                Err(Falha::Caiu(e)) if caiu.is_none() && durou < Duration::from_secs(8) => ("recusada", e),
                Err(Falha::Caiu(e)) => ("caiu", e),
            };
            if s.parar.load(Relaxed) {
                return "";
            }
            log!("live: {}: {motivo} depois de {:.1} s: {}", s.plataforma.id(), inicio.elapsed().as_secs_f32(), s.sem_chave(&texto));
            if durou > Duration::from_secs(20) {
                (espera, caiu) = (1, None);
            }
            // Quem nunca entrou no ar recebe a resposta na hora. Quem já estava, espera a internet voltar.
            if (caiu.is_none() && motivo != "caiu") || caiu.is_some_and(|c| c.elapsed() > DESISTE) {
                if caiu.is_some() {
                    self.avisar(s, ("A live acabou", "A internet não voltou a tempo"), ("saiu do ar", "A conexão não voltou a tempo. O resto continua"), false);
                }
                return if caiu.is_some() { "caiu" } else { motivo };
            }
            *s.fase.lock() = Fase::Religando;
            if caiu.is_none() {
                caiu = Some(Instant::now());
                self.avisar(s, ("A live caiu", "Tentando voltar sozinha"), ("caiu", "Tentando voltar. O resto da live continua"), false);
            }
            let volta = Instant::now() + Duration::from_secs(espera);
            while Instant::now() < volta && !s.parar.load(Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
            }
            if s.parar.load(Relaxed) {
                return "";
            }
            espera = (espera * 2).min(8);
        }
    }

    /// O conjunto, e cada canal em `saidas`. Com um no ar, a live está no ar.
    pub fn estado(&self) -> Value {
        let (mut geral, mut kbps, mut segundos) = (0, 0, 0);
        const FASES: [&str; 4] = ["fim", "conectando", "religando", "no_ar"];
        let saidas: Vec<_> = self.saidas().iter().map(|s| {
            let (n, motivo) = match *s.fase.lock() {
                Fase::Fim(m) => (0, m),
                Fase::Conectando => (1, ""),
                Fase::Religando => (2, ""),
                Fase::NoAr => (3, ""),
            };
            let k = if n == 3 { s.kbps.load(Relaxed) } else { 0 };
            geral = geral.max(n);
            kbps += k;
            let t = s.comeco.lock().map_or(0, |t| t.elapsed().as_secs());
            segundos = segundos.max(t);
            json!({"plataforma": s.plataforma.id(), "fase": FASES[n], "motivo": motivo, "kbps": k, "segundos": t})
        }).collect();
        json!({
            "fase": FASES[geral], "motivo": if geral == 0 { *self.fim.lock() } else { "" }, "ensaio": self.ensaio, "volto": self.volto(), "mudo": self.mudo.load(Relaxed),
            "segundos": segundos, "kbps": kbps, "taxa": (self.bitrate + crate::audio::SOM_DA_LIVE) / 1000, "saidas": saidas,
        })
    }

    /// Uma conexão, do começo ao fim. Termina bem só quando mandam parar.
    pub fn conexao(&self, s: &Saida, parar: &AtomicBool) -> Result<(), Falha> {
        let mut r = Rtmp::abrir(&s.destino, |t| *s.tcp.lock() = Some(t))?;
        *s.no_ar.lock() = Some(Instant::now());
        if s.comeco.lock().is_some() {
            self.avisar(s, ("A live voltou", "Quem assiste volta a ver o jogo"), ("voltou", "Quem assiste volta a ver o jogo"), true);
        }
        s.comeco.lock().get_or_insert_with(Instant::now);
        *s.fase.lock() = Fase::NoAr;
        // O que ficou parado antes de conectar não interessa mais.
        s.fila.lock().clear();
        s.esperar_inteiro.store(true, Relaxed);
        let fim = self.enviar(s, &mut r, parar);
        // Com `parar`, um envio preso é cortado por `encerrar`: não é queda.
        if fim.is_err() && !parar.load(Relaxed) {
            return fim.map_err(|e| Falha::Caiu(e.to_string()));
        }
        r.despedir(&s.destino.nome);
        Ok(())
    }

    fn enviar(&self, s: &Saida, r: &mut Rtmp, parar: &AtomicBool) -> std::io::Result<()> {
        let mut m = Montagem { silencio: self.silencio.clone(), ..Default::default() };
        let (mut quadros, mut bytes, mut aviso) = (0, 0, Instant::now());
        while !parar.load(Relaxed) {
            r.atender()?;
            let Some(item) = s.fila.lock().pop_front() else {
                std::thread::sleep(Duration::from_millis(4));
                continue;
            };
            m.prontas.clear();
            let mut saiu = None;
            match item {
                Item::Imagem(p, cabeca) => {
                    if m.imagem(&p, cabeca.as_deref().map(Vec::as_slice)) {
                        r.descrever(json!({
                            "width": self.tamanho.0, "height": self.tamanho.1, "framerate": self.fps, "videocodecid": 7, "videodatarate": self.bitrate / 1000,
                            "audiocodecid": 10, "audiosamplerate": 48000, "audiosamplesize": 16, "stereo": true, "encoder": "AfterClutch",
                        }))?;
                        log!("live: {} no ar, tempo zero em {}", s.plataforma.id(), agora_ms() - (clock::now() - p.pts) / 10_000);
                    }
                    saiu = Some(p.pts);
                }
                Item::Som(p) => m.som(&p),
            }
            for (tipo, ms, corpo) in &m.prontas {
                r.midia(*tipo, *ms, corpo)?;
                bytes += corpo.len() as u64;
                s.bytes.fetch_add(corpo.len() as u64, Relaxed);
            }
            if let Some(pts) = saiu {
                quadros += 1;
                s.quadros.fetch_add(1, Relaxed);
                s.espera.fetch_max(((clock::now() - pts) / 10_000).max(0) as u64, Relaxed);
            }
            if aviso.elapsed() > Duration::from_secs(5) {
                let t = aviso.elapsed().as_secs_f32();
                s.kbps.store((bytes as f32 / t / 125.0) as u64, Relaxed);
                log!("live: {}: {:.1} quadros/s, {:.0} kbps, {} na fila, {} pulados", s.plataforma.id(), quadros as f32 / t, bytes as f32 / t / 125.0, s.fila.lock().len(), s.pulados.load(Relaxed));
                (quadros, bytes, aviso) = (0, 0, Instant::now());
            }
        }
        Ok(())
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
    silencio: Vec<u8>,
    /// Até onde já há som.
    som_ate: i64,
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
                    if self.enviada.is_none() {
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
        if abre {
            (self.zero, self.som_ate) = (Some(p.pts), p.pts);
        }
        // Sem som do jogo, vai silêncio: as plataformas esperam as duas faixas sempre andando.
        self.silencio_ate(p.pts - ATRASO_DO_SOM);
        let Some(ms) = self.ms(p.pts) else { return false };
        let dados = mux::avcc(&p.data);
        self.etiqueta(9, ms, &[&[if p.key { 0x17 } else { 0x27 }, 1, 0, 0, 0], &dados]);
        abre
    }

    fn som(&mut self, p: &Packet) {
        // Na volta do som, sem buraco: em alguns tocadores ele desencontraria a voz da imagem.
        if self.enviada.is_some() && self.zero.is_some() {
            self.silencio_ate(p.pts - PACOTE / 2);
        }
        self.som_puro(p);
    }

    fn silencio_ate(&mut self, pts: i64) {
        while !self.silencio.is_empty() && pts > self.som_ate {
            let s = Packet { pts: self.som_ate, key: true, data: self.silencio.clone() };
            self.som_puro(&s);
        }
    }

    fn som_puro(&mut self, p: &Packet) {
        // Meio pacote de folga: as faixas de som de duas gravações não começam no mesmo ponto.
        if let Some(ms) = self.ms(p.pts).filter(|_| p.pts >= self.som_ate - PACOTE / 2) {
            self.som_ate = p.pts + PACOTE;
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
        let d = Plataforma::Twitch.destino("live_1_a", true).unwrap();
        assert!(d.seguro && d.conferir && d.nome == "live_1_a?bandwidthtest=true");
        assert_eq!(Saida::nova(Plataforma::Twitch, d).sem_chave("erro em live_1_a?x"), "erro em ***?x");
    }

    #[test]
    fn imagem_e_som_no_mesmo_tempo() {
        let cabeca = [0, 0, 0, 1, 0x67, 0x64, 0, 0x2a, 5, 0, 0, 0, 1, 0x68, 6];
        let mut f = Montagem::default();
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
        let l = Live::nova(vec![(Plataforma::Twitch, Plataforma::Twitch.destino("", true).unwrap())], true, (1920, 1080), 60);
        let s = l.saidas()[0].clone();
        l.cabeca(Fonte::Jogo, vec![1]);
        for n in 0..500 {
            l.imagem(Fonte::Jogo, quadro(n * 16, n % 120 == 0));
        }
        let f = s.fila.lock();
        let v: Vec<_> = f.iter().filter_map(|i| if let Item::Imagem(p, c) = i { Some((p.pts, p.key, c.is_some())) } else { None }).collect();
        assert!(v[0].1 && v[0].2 && v.last().unwrap().0 - v[0].0 <= FILA);
        assert_eq!(v.len() as u64 + s.pulados.load(Relaxed), 500);
    }

    #[test]
    fn canal_lento_ou_encerrado_nao_mexe_nos_outros() {
        use Plataforma::*;
        let d = |p: Plataforma| (p, p.destino("a-b", false).unwrap());
        // Só o YouTube aceita 9 Mbps. Junto com outro, vale o que serve para todos.
        assert_eq!(Live::nova(vec![d(YouTube)], false, (1920, 1080), 60).estado()["taxa"], 9000);
        let l = Arc::new(Live::nova(vec![d(Twitch), d(Kick), d(YouTube)], false, (1920, 1080), 60));
        assert_eq!(l.estado()["taxa"], 6000);
        let [t, k, y] = &l.saidas()[..] else { panic!() };
        *y.fase.lock() = Fase::Fim("recusada");
        for n in 0..500 {
            l.imagem(Fonte::Jogo, quadro(n * 16, n % 120 == 0));
            // A Twitch acompanha; o Kick está com a internet presa.
            t.fila.lock().clear();
        }
        assert_eq!((t.pulados.load(Relaxed), y.fila.lock().len()), (0, 0));
        assert!(k.pulados.load(Relaxed) > 0);
        // Quem já está na live não entra de novo; quem saiu, entra. O fim de um não é o fim da live.
        assert!(!l.juntar(Kick, d(Kick).1));
        *t.fase.lock() = Fase::NoAr;
        l.terminou(k, "caiu");
        let e = l.estado();
        assert!(!l.parar.load(Relaxed) && e["fase"] == "no_ar" && e["motivo"] == "" && e["saidas"][1]["motivo"] == "caiu");
        l.terminou(t, "");
        let e = l.estado();
        assert!(l.parar.load(Relaxed) && e["fase"] == "fim" && e["motivo"] == "");
        assert!(!l.juntar(Kick, d(Kick).1));
    }

    #[test]
    fn so_o_ensaio_fica_fora_do_ar() {
        use Plataforma::*;
        let (e, v) = (Twitch.destino("live_1_a", true).unwrap(), Twitch.destino("live_1_a", false).unwrap());
        assert_eq!((e.nome.as_str(), v.nome.as_str()), ("live_1_a?bandwidthtest=true", "live_1_a"));
        // Sem ensaio na plataforma, pedir um não pode pôr o canal no ar.
        assert!(Kick.destino("sk_1", true).is_none() && YouTube.destino("a-b", true).is_none());
        let (k, o, y) = (Kick.destino("sk_1", false).unwrap(), Kick.destino("sk_1\nx.live-video.net", false).unwrap(), YouTube.destino("a-b", false).unwrap());
        assert_eq!((k.servidor.as_str(), k.app.as_str(), k.nome.as_str()), (Kick.servidor(), "app", "sk_1"));
        assert_eq!((o.servidor.as_str(), o.nome.as_str()), ("x.live-video.net", "sk_1"));
        assert_eq!((y.servidor.as_str(), y.app.as_str(), y.nome.as_str()), ("a.rtmps.youtube.com", "live2", "a-b"));
        assert!([k, o, y].iter().all(|d| d.seguro && d.conferir && d.porta == 443));
        assert!(v.seguro && v.conferir && v.servidor == e.servidor);
    }

    #[test]
    fn ja_volto_entra_e_sai_em_quadro_inteiro() {
        let l = Live::nova(vec![(Plataforma::Twitch, Plataforma::Twitch.destino("", true).unwrap())], true, (1920, 1080), 60);
        let s = l.saidas()[0].clone();
        l.cabeca(Fonte::Jogo, vec![1]);
        l.cabeca(Fonte::Volto, vec![2]);
        let som = || l.som(Packet { pts: 0, key: true, data: vec![1] });
        let sons = || s.fila.lock().iter().filter(|i| matches!(i, Item::Som(_))).count();
        l.imagem(Fonte::Jogo, quadro(5, true));
        // Com o jogo na tela, o "Já volto" não toma o lugar.
        l.imagem(Fonte::Volto, quadro(10, true));
        som();
        assert!(!l.volto() && sons() == 1);
        l.fora.store(true, Relaxed);
        som();
        assert_eq!(sons(), 1);
        l.imagem(Fonte::Volto, quadro(20, false));
        assert!(!l.volto());
        l.imagem(Fonte::Volto, quadro(30, true));
        l.imagem(Fonte::Jogo, quadro(40, false));
        // De volta ao jogo: o som só volta junto com a imagem.
        l.fora.store(false, Relaxed);
        som();
        assert!(l.volto() && sons() == 1);
        l.imagem(Fonte::Jogo, quadro(25, true));
        som();
        assert!(!l.volto() && sons() == 2);
        let f = s.fila.lock();
        let v: Vec<_> = f.iter().filter_map(|i| if let Item::Imagem(p, c) = i { Some((p.pts / 10_000, c.as_ref().unwrap()[0])) } else { None }).collect();
        assert_eq!(v, [(5, 1), (30, 2), (31, 1)]);
    }

    #[test]
    fn sem_som_vai_silencio_sem_buraco() {
        let mut f = Montagem { silencio: vec![9], ..Default::default() };
        let cabeca = [0, 0, 0, 1, 0x67, 0x64, 0, 0x2a, 5, 0, 0, 0, 1, 0x68, 6];
        for n in 0..300i64 {
            f.imagem(&quadro(1000 + n * 16, n == 0), Some(&cabeca));
            // O jogo tem som só no meio, 100 ms atrás da imagem.
            if (100..200).contains(&n) {
                f.som(&Packet { pts: (900 + n * 16) * 10_000, key: true, data: vec![7] });
            }
        }
        let s: Vec<_> = f.prontas.iter().filter(|t| t.0 == 8 && t.2[1] == 1).map(|t| (t.1, t.2[2])).collect();
        assert!(s.windows(2).all(|j| j[1].0 > j[0].0 && j[1].0 - j[0].0 < 35), "{s:?}");
        assert!(s.iter().any(|x| x.1 == 7) && s[0].1 == 9 && s.last().unwrap().1 == 9);
    }
}
