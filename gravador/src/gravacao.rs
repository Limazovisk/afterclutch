//! O gravador: um vídeo sem limite de tempo. A gravação tem a captura dela, com a imagem, os sons e a qualidade da
//! página "Gravar vídeo", que só existe enquanto grava. Aqui, o que ela comprime passa por uma fila curta na memória e
//! vai para o arquivo.
//!
//! O arquivo cresce em pedaços de uns dois segundos que já tocam sozinhos. Ao parar, só o índice é
//! escrito no fim. Se o PC desligar no meio, a marca em `gravacao\` faz a próxima abertura terminar.

use crate::clock::{self, SECOND};
use crate::deposito::Guardado;
use crate::mux::{self, Cabeca};
use crate::ring::{Marca, Ring, VideoFormat};
use crate::rt::Mutex;
use crate::rt::fs::{BufWriter, File};
use crate::{ajustes, notificacao, pastas, util};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Com menos que isto livre no disco, a gravação termina direito em vez de falhar.
const LIVRE_MINIMO: u64 = 1_000_000_000;
/// E nem começa com menos que isto.
const LIVRE_INICIO: u64 = 2_000_000_000;
/// O maior arquivo que um disco FAT32 aceita, com folga para o índice.
const TETO_FAT: u64 = 3_900_000_000;

/// A pessoa mandou gravar. Pode ainda faltar o jogo voltar para a frente.
pub static QUER: AtomicBool = AtomicBool::new(false);
static ATUAL: Mutex<Option<Arc<Andamento>>> = Mutex::new(None);
/// Por que a última não começou ou parou sozinha.
static MOTIVO: Mutex<String> = Mutex::new(String::new());

pub fn avisar(t: &str) {
    *MOTIVO.lock() = t.into();
}

pub fn em_andamento() -> bool {
    ATUAL.lock().is_some()
}

pub fn estado() -> Value {
    if let Some(a) = ATUAL.lock().as_ref() {
        let inicio = a.inicio.load(Ordering::Relaxed);
        let parando = a.parar.load(Ordering::Relaxed) != SEGUE;
        return json!({
            "fase": if parando { "salvando" } else { "gravando" },
            "segundos": if inicio > 0 && !parando { (clock::now() - inicio) / SECOND } else { 0 },
            "bytes": a.bytes.load(Ordering::Relaxed),
        });
    }
    json!({"fase": if QUER.load(Ordering::Relaxed) { "esperando" } else { "parado" }, "motivo": *MOTIVO.lock()})
}

/// Arquivos ainda abertos: não aparecem na lista.
static ABERTAS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

pub fn aberta(p: &Path) -> bool {
    ABERTAS.lock().iter().any(|a| a == p)
}

const SEGUE: u8 = 0;
/// A pessoa parou: o som, que chega um pouco depois da imagem, ainda vem.
const PARA: u8 = 1;
/// A captura já terminou: não vem mais nada.
const ACABOU: u8 = 2;

#[derive(Default)]
struct Andamento {
    parar: AtomicU8,
    /// Já pegou o que precisava da fila: a captura pode parar.
    colhido: AtomicBool,
    inicio: AtomicI64,
    bytes: AtomicU64,
}

pub struct Gravador {
    a: Arc<Andamento>,
    linha: Option<JoinHandle<()>>,
}

impl Gravador {
    /// `camera`: a webcam vai em uma faixa separada, e vale esperar um pouco por ela.
    pub fn comecar(anel: &Arc<Mutex<Ring>>, jogo: String, pasta: PathBuf, camera: bool, ultimo: &Arc<Mutex<String>>) -> Self {
        let a = Arc::new(Andamento::default());
        let (anel, b, ultimo) = (anel.clone(), a.clone(), ultimo.clone());
        *ATUAL.lock() = Some(a.clone());
        let linha = std::thread::spawn(move || {
            let r = gravar(&anel, &b, &jogo, &pasta, camera, &ultimo);
            b.colhido.store(true, Ordering::Relaxed);
            *ATUAL.lock() = None;
            util::tocar_aviso(r.is_ok());
            match r {
                Ok(aviso) => {
                    avisar(aviso.as_deref().unwrap_or(""));
                    let s = (b.inicio.load(Ordering::Relaxed) / SECOND) as u32;
                    notificacao::mostrar("Gravação salva", &aviso.unwrap_or_else(|| format!("{jogo} · {}", crate::duracao(s))), true);
                }
                Err(e) => {
                    log!("gravacao: {e}");
                    avisar(&crate::maiuscula(&e));
                    notificacao::mostrar("A gravação parou", &crate::maiuscula(&e), false);
                }
            }
            crate::devolver_memoria();
            crate::reler();
        });
        Self { a, linha: Some(linha) }
    }

    pub fn parar(&self) {
        let _ = self.a.parar.compare_exchange(SEGUE, PARA, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// A captura terminou e a fila vai ser esvaziada: espera o gravador pegar o que falta.
    pub fn acabou(&self) {
        self.a.parar.store(ACABOU, Ordering::Relaxed);
        let limite = Instant::now() + Duration::from_secs(2);
        while !self.a.colhido.load(Ordering::Relaxed) && Instant::now() < limite {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Mandaram parar e já não precisa de mais nada da captura.
    pub fn colhido(&self) -> bool {
        self.pediram() && self.a.colhido.load(Ordering::Relaxed)
    }

    pub fn terminou(&self) -> bool {
        self.linha.as_ref().is_none_or(|l| l.is_finished())
    }

    /// Terminou porque mandaram, e não por um problema.
    pub fn pediram(&self) -> bool {
        self.a.parar.load(Ordering::Relaxed) != SEGUE
    }
}

impl Drop for Gravador {
    fn drop(&mut self) {
        self.a.parar.store(ACABOU, Ordering::Relaxed);
        if let Some(l) = self.linha.take() {
            let _ = l.join();
        }
    }
}

enum Fim {
    Parou,
    /// A imagem mudou de tamanho ou o disco não aceita arquivo maior: continua em outro.
    Outro,
    DiscoCheio,
}

/// Grava até pedirem para parar. Devolve um aviso para mostrar no lugar do normal.
fn gravar(anel: &Mutex<Ring>, a: &Andamento, jogo: &str, escolhida: &Path, camera: bool, ultimo: &Mutex<String>) -> Result<Option<String>, String> {
    let (mut pasta, mut trocou, mut total) = (escolhida.to_path_buf(), false, 0);
    loop {
        if !pastas::aceita(&pasta) && pasta != pastas::gravacoes(&Value::Null) {
            log!("gravacao: a pasta escolhida falhou");
            (pasta, trocou) = (pastas::gravacoes(&Value::Null), true);
            std::fs::create_dir_all(&pasta).map_err(|e| e.to_string())?;
        }
        if pastas::livre(&pasta).is_some_and(|l| l < LIVRE_INICIO) {
            return Err("o disco está quase cheio".into());
        }
        let (fim, durou, nome) = um_arquivo(anel, a, jogo, &pasta, camera, total)?;
        total += durou;
        *ultimo.lock() = nome;
        match fim {
            Fim::Outro if a.parar.load(Ordering::Relaxed) == SEGUE => {}
            _ => {
                // Daqui em diante, guarda a duração.
                a.inicio.store(total, Ordering::Relaxed);
                return Ok(match fim {
                    Fim::DiscoCheio => Some("Parou porque o disco está quase cheio".into()),
                    _ if trocou => Some("Em Vídeos: a pasta escolhida falhou".into()),
                    _ => None,
                });
            }
        }
    }
}

/// `antes`: quanto já foi gravado em outros arquivos desta vez.
fn um_arquivo(anel: &Mutex<Ring>, a: &Andamento, jogo: &str, pasta: &Path, camera: bool, antes: i64) -> Result<(Fim, i64, String), String> {
    a.colhido.store(false, Ordering::Relaxed);
    let mut marca = Marca::default();
    let mut filas: Vec<VecDeque<Guardado>> = Vec::new();
    let comeco = Instant::now();
    // A captura começou junto com a gravação: o primeiro quadro dela é o primeiro do arquivo.
    let (formato, da_camera, nomes) = loop {
        let n = colher(anel, &mut marca);
        juntar(&mut filas, n.filas);
        let pronta = !camera || n.camera.is_some() && filas.last().is_some_and(|f| !f.is_empty());
        if let Some(f) = n.formato.filter(|_| filas.first().is_some_and(|v| !v.is_empty())) {
            if pronta || comeco.elapsed() > Duration::from_secs(3) {
                break (f, n.camera.filter(|_| pronta && camera), n.nomes);
            }
        }
        if a.parar.load(Ordering::Relaxed) != SEGUE || comeco.elapsed() > Duration::from_secs(10) {
            return Err("a imagem não chegou".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let t0 = filas[0][0].pts;
    let params = |f: &VideoFormat, v: &VecDeque<Guardado>| {
        let do_quadro = v.iter().filter(|p| p.key).take(3).find_map(|p| mux::find_param_sets([p.ler().ok()?.as_slice()]));
        do_quadro.or_else(|| mux::find_param_sets([f.seq_header.as_slice()]))
    };
    let (sps, pps) = params(&formato, &filas[0]).ok_or("a imagem veio sem os dados dela")?;
    let camera = da_camera.and_then(|f| params(&f, filas.last()?).map(|(s, p)| (f, s, p)));
    let cab = Cabeca { formato, sps, pps, sons: nomes, camera };

    let nome = format!("{jogo} {}", util::agora());
    let (arquivo, destino) = criar(pasta, &nome).map_err(|e| e.to_string())?;
    let _aberta = Aberta::nova(&destino);
    let anotacao = marcar(&destino, &cab);
    let sincroniza = arquivo.try_clone().map_err(|e| e.to_string())?;
    let mut w = BufWriter::new(arquivo, 256 << 10);
    let inicio = cab.comeco();
    let mut bytes = inicio.len() as u64;
    let mut r = w.write_all(&inicio).map_err(|e| e.message());
    a.inicio.store(t0 - antes, Ordering::Relaxed);
    log!("gravacao: comecou, {}x{} @ {} fps, {} faixas de som, camera {}", cab.formato.width, cab.formato.height, cab.formato.fps, cab.sons.len(), cab.camera.is_some());

    let teto = if fat32(&destino) { TETO_FAT } else { u64::MAX };
    let (mut pedacos, mut gravado_em, mut olhou, mut fim) = (0u32, Instant::now(), Instant::now(), None);
    let mut parar_em: Option<(i64, Instant)> = None;
    while r.is_ok() && fim.is_none() {
        let n = colher(anel, &mut marca);
        let mudou = n.formato.is_some_and(|f| (f.width, f.height, f.fps) != (cab.formato.width, cab.formato.height, cab.formato.fps));
        if mudou {
            fim = Some(Fim::Outro);
        } else {
            juntar(&mut filas, n.filas);
        }
        match a.parar.load(Ordering::Relaxed) {
            SEGUE => {}
            PARA => {
                let (ate, limite) = *parar_em.get_or_insert_with(|| (clock::now(), Instant::now() + Duration::from_millis(800)));
                let chegou = (1..=cab.sons.len()).all(|i| filas[i].back().is_some_and(|p| p.pts >= ate));
                if chegou || Instant::now() > limite {
                    fim = Some(Fim::Parou);
                    filas.iter_mut().for_each(|f| f.retain(|p| p.pts <= ate));
                }
            }
            _ => fim = Some(Fim::Parou),
        }
        if fim.is_some() {
            a.colhido.store(true, Ordering::Relaxed);
        }
        // Cada pedaço vai de um quadro inteiro até o próximo.
        while r.is_ok() {
            let Some(k) = filas[0].iter().skip(1).position(|p| p.key).map(|i| i + 1) else { break };
            let ate = filas[0][k].pts;
            r = pedaco(&mut w, &cab, &mut filas, &mut pedacos, t0, Some((k, ate)), &mut bytes);
        }
        if fim.is_some() && r.is_ok() && !filas[0].is_empty() {
            r = pedaco(&mut w, &cab, &mut filas, &mut pedacos, t0, None, &mut bytes);
        }
        a.bytes.store(bytes, Ordering::Relaxed);
        if bytes > teto {
            fim = fim.or(Some(Fim::Outro));
        }
        if gravado_em.elapsed() > Duration::from_secs(10) {
            gravado_em = Instant::now();
            let _ = sincroniza.sync_data();
        }
        if olhou.elapsed() > Duration::from_secs(5) {
            olhou = Instant::now();
            if pastas::livre(pasta).is_some_and(|l| l < LIVRE_MINIMO) {
                fim = fim.or(Some(Fim::DiscoCheio));
            }
        }
        if fim.is_none() {
            std::thread::sleep(Duration::from_millis(if parar_em.is_some() { 30 } else { 250 }));
        }
    }
    drop(w);
    if let Err(e) = &r {
        log!("gravacao: nao escreveu: {e}");
    }
    let fechou = mux::fechar(&sincroniza, &cab);
    drop(sincroniza);
    let Some(durou) = fechou.map_err(|e| format!("não consegui terminar o arquivo: {e}"))? else {
        let _ = std::fs::remove_file(&destino);
        let _ = anotacao.map(std::fs::remove_file);
        return Err(r.err().unwrap_or_else(|| "não deu tempo de gravar nada".into()));
    };
    let _ = anotacao.map(std::fs::remove_file);
    log!("gravacao: salva, {:.1} s, {} MB, {pedacos} pedacos", durou as f64 / SECOND as f64, bytes / 1_000_000);
    // O que já tinha sido escrito está salvo; o motivo de parar ainda é contado.
    r.map_err(|e| format!("{e} O que foi gravado até aqui está salvo."))?;
    Ok((fim.unwrap_or(Fim::Parou), durou, destino.file_stem().unwrap_or_default().to_string_lossy().into_owned()))
}

/// O que já foi copiado sai da memória.
fn colher(anel: &Mutex<Ring>, marca: &mut Marca) -> crate::ring::Novos {
    let mut r = anel.lock();
    let n = r.desde(marca);
    r.soltar(marca);
    n
}

fn juntar(filas: &mut Vec<VecDeque<Guardado>>, novas: Vec<Vec<Guardado>>) {
    filas.resize_with(filas.len().max(novas.len()), VecDeque::new);
    for (f, n) in filas.iter_mut().zip(novas) {
        f.extend(n);
    }
}

/// Escreve os `k` primeiros quadros e os sons até ali. Sem `corte`, tudo o que resta.
fn pedaco(w: &mut BufWriter, cab: &Cabeca, filas: &mut [VecDeque<Guardado>], n: &mut u32, t0: i64, corte: Option<(usize, i64)>, bytes: &mut u64) -> Result<(), String> {
    let partes: Vec<Vec<Guardado>> = filas
        .iter_mut()
        .enumerate()
        .map(|(i, f)| {
            let q = match corte {
                None => f.len(),
                Some((k, _)) if i == 0 => k,
                Some((_, ate)) => f.iter().take_while(|p| p.pts < ate).count(),
            };
            f.drain(..q).filter(|p| p.pts >= t0).collect()
        })
        .collect();
    *n += 1;
    *bytes += mux::pedaco(w, cab, *n, t0, &partes, corte.map(|c| c.1)).and_then(|b| w.flush().map(|_| b)).map_err(|e| e.message())?;
    Ok(())
}

/// Nunca grava por cima de outro vídeo.
fn criar(pasta: &Path, nome: &str) -> std::io::Result<(File, PathBuf)> {
    let mut n = 1;
    loop {
        let p = pasta.join(if n == 1 { format!("{nome}.mp4") } else { format!("{nome} ({n}).mp4") });
        match std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&p) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 100 => n += 1,
            r => return r.map(|f| (f, p)),
        }
    }
}

struct Aberta(PathBuf);

impl Aberta {
    fn nova(p: &Path) -> Self {
        ABERTAS.lock().push(p.into());
        Self(p.into())
    }
}

impl Drop for Aberta {
    fn drop(&mut self) {
        ABERTAS.lock().retain(|p| *p != self.0);
    }
}

fn fat32(p: &Path) -> bool {
    use windows::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};
    let nome: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
    let (mut raiz, mut tipo) = ([0u16; 260], [0u16; 32]);
    unsafe {
        GetVolumePathNameW(windows::core::PCWSTR(nome.as_ptr()), &mut raiz).is_ok()
            && GetVolumeInformationW(windows::core::PCWSTR(raiz.as_ptr()), None, None, None, None, Some(&mut tipo)).is_ok()
            && String::from_utf16_lossy(&tipo).starts_with("FAT")
    }
}

// ---------------------------------------------------------------------------
// Uma gravação interrompida pelo PC

fn pasta_das_marcas() -> PathBuf {
    ajustes::pasta().join("gravacao")
}

fn marcar(destino: &Path, cab: &Cabeca) -> Option<PathBuf> {
    let p = pasta_das_marcas();
    let m = p.join(format!("{}.json", util::agora()));
    let v = json!({"arquivo": destino, "cabeca": cab.anotar()});
    std::fs::create_dir_all(&p).and_then(|_| std::fs::write(&m, v.to_string())).ok().map(|_| m)
}

/// Ao abrir o programa: termina o que uma queda de energia deixou pela metade.
pub fn recuperar() {
    let marcas: Vec<PathBuf> = std::fs::read_dir(pasta_das_marcas()).into_iter().flatten().flatten().map(|e| e.path()).collect();
    if marcas.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        for m in marcas {
            let Some(v) = std::fs::read(&m).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
                let _ = std::fs::remove_file(&m);
                continue;
            };
            let arquivo = PathBuf::from(v["arquivo"].as_str().unwrap_or_default());
            // Um disco desligado agora pode voltar: a marca espera por ele.
            if !arquivo.parent().is_some_and(|p| p.is_dir()) {
                continue;
            }
            if let (Some(cab), true) = (Cabeca::de(&v["cabeca"]), arquivo.is_file()) {
                let _aberta = Aberta::nova(&arquivo);
                let r = std::fs::OpenOptions::new().read(true).write(true).open(&arquivo).and_then(|f| mux::fechar(&f, &cab));
                match r {
                    Ok(Some(d)) => {
                        log!("gravacao: recuperada, {} s", d / SECOND);
                        notificacao::mostrar("Gravação recuperada", &format!("O PC desligou no meio. {} salvos.", crate::duracao((d / SECOND) as u32)), true);
                    }
                    // O arquivo fica: pode estar preso por outro programa.
                    Err(e) => {
                        log!("gravacao: nao recuperei: {e}");
                        continue;
                    }
                    Ok(None) => {}
                }
            }
            let _ = std::fs::remove_file(&m);
        }
    });
}
