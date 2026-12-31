//! Motor de corte: lê o clipe, gera miniaturas e onda, e exporta com o FFmpeg.
//! Todos os cortes são contados em quadros, para o resultado cair no quadro exato.

use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// Sem janela de console e com prioridade abaixo do normal, para não atrapalhar o jogo.
const FLAGS: u32 = 0x0800_0000 | 0x0000_4000;

#[derive(Clone, Debug)]
pub struct Info {
    pub duracao: f64,
    pub quadros: u64,
    pub fps_num: u64,
    pub fps_den: u64,
    pub largura: u64,
    pub altura: u64,
    /// Nome de cada faixa de áudio, na ordem do arquivo. A primeira é a mistura de todas.
    pub faixas: Vec<String>,
    pub camera: Option<Camera>,
}

/// A webcam, quando foi gravada: a segunda faixa de vídeo do clipe.
#[derive(Clone, Debug)]
pub struct Camera {
    pub largura: u64,
    pub altura: u64,
    /// Segundos do clipe em que a imagem dela começa.
    pub inicio: f64,
    /// Onde entra no arquivo exportado. `None`: fica de fora.
    pub lugar: Option<Lugar>,
}

/// Canto de cima à esquerda e largura, de 0 a 1, em relação à imagem do jogo.
#[derive(Clone, Copy, Debug)]
pub struct Lugar {
    pub x: f64,
    pub y: f64,
    pub l: f64,
}

impl Info {
    pub fn fps(&self) -> f64 {
        self.fps_num as f64 / self.fps_den as f64
    }

    /// Posição e tamanho da câmera em pixels pares, sempre dentro da imagem.
    fn camera_em_pixels(&self) -> Option<[u64; 4]> {
        let c = self.camera.as_ref()?;
        let p = c.lugar?;
        let (w, h) = (self.largura as f64, self.altura as f64);
        let forma = c.altura as f64 / c.largura as f64;
        let par = |v: f64| (v / 2.0).round() as u64 * 2;
        let l = (p.l.clamp(0.05, 1.0) * w).min(h / forma);
        let (cl, ca) = (par(l).max(2), par(l * forma).max(2));
        let cabe = |v: f64, livre: u64| par(v.max(0.0)).min(livre & !1);
        Some([cabe(p.x * w, self.largura.saturating_sub(cl)), cabe(p.y * h, self.altura.saturating_sub(ca)), cl, ca])
    }
}

/// Permite cancelar e encerrar o programa auxiliar (FFmpeg ou curl) que estiver rodando.
#[derive(Default)]
pub struct Controle {
    cancelado: AtomicBool,
    pub(crate) filho: Mutex<Option<Child>>,
}

impl Controle {
    pub fn reiniciar(&self) {
        self.cancelado.store(false, Ordering::SeqCst);
    }
    pub fn cancelar(&self) {
        self.cancelado.store(true, Ordering::SeqCst);
        if let Some(f) = self.filho.lock().unwrap().as_mut() {
            let _ = f.kill();
        }
    }
    pub fn foi_cancelado(&self) -> bool {
        self.cancelado.load(Ordering::SeqCst)
    }
}

fn comando(programa: &str) -> Command {
    let mut c = Command::new(programa);
    c.creation_flags(FLAGS).stdin(Stdio::null());
    c
}

fn nao_abriu(nome: &str, e: std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        return format!("Falta o {nome}.exe. Coloque o ffmpeg.exe e o ffprobe.exe na mesma pasta do AfterClutch.");
    }
    format!("Não consegui abrir o {nome}: {e}")
}

fn rodar(c: &mut Command, nome: &str) -> Result<Vec<u8>, String> {
    let s = c
        .output()
        .map_err(|e| nao_abriu(nome, e))?;
    if s.status.success() {
        Ok(s.stdout)
    } else {
        Err(format!("{nome}: {}", ultimas_linhas(&String::from_utf8_lossy(&s.stderr))))
    }
}

fn ultimas_linhas(t: &str) -> String {
    let l: Vec<&str> = t.lines().filter(|x| !x.trim().is_empty()).collect();
    l[l.len().saturating_sub(4)..].join("\n")
}

fn fracao(t: &str) -> Option<(u64, u64)> {
    let (a, b) = t.split_once('/')?;
    let (a, b) = (a.parse().ok()?, b.parse().ok()?);
    (a > 0 && b > 0).then_some((a, b))
}

pub fn ler(arquivo: &Path) -> Result<Info, String> {
    let saida = rodar(
        comando("ffprobe")
            .args(["-v", "error", "-show_format", "-show_streams", "-of", "json"])
            .arg(arquivo),
        "ffprobe",
    )?;
    let v: Value = serde_json::from_slice(&saida).map_err(|e| e.to_string())?;
    let vazio = vec![];
    let fluxos = v["streams"].as_array().unwrap_or(&vazio);
    let video = fluxos
        .iter()
        .find(|s| s["codec_type"] == "video")
        .ok_or("Este arquivo não tem vídeo.")?;
    let (fps_num, fps_den) = video["avg_frame_rate"]
        .as_str()
        .and_then(fracao)
        .or_else(|| video["r_frame_rate"].as_str().and_then(fracao))
        .ok_or("Não consegui ler a taxa de quadros.")?;
    let segundos = |x: &Value| x.as_str().and_then(|t| t.parse::<f64>().ok());
    // Só a do gravador: outros programas põem uma capa como segunda imagem.
    let camera = fluxos
        .iter()
        .find(|s| s["codec_type"] == "video" && s["tags"]["handler_name"] == "Camera")
        .and_then(|s| {
            Some(Camera {
                largura: s["width"].as_u64().filter(|&x| x > 0)?,
                altura: s["height"].as_u64().filter(|&x| x > 0)?,
                inicio: segundos(&s["start_time"]).unwrap_or(0.0).max(0.0),
                lugar: None,
            })
        });
    let duracao = segundos(&video["duration"])
        .or_else(|| segundos(&v["format"]["duration"]))
        .ok_or("Não consegui ler a duração.")?;
    let quadros = (duracao * fps_num as f64 / fps_den as f64).round() as u64;
    if quadros == 0 {
        return Err("O clipe está vazio.".into());
    }
    let faixas = fluxos
        .iter()
        .filter(|s| s["codec_type"] == "audio")
        .map(|s| {
            s["tags"]["handler_name"]
                .as_str()
                .unwrap_or("Audio")
                .to_string()
        })
        .collect();
    Ok(Info {
        duracao,
        quadros,
        fps_num,
        fps_den,
        largura: video["width"].as_u64().unwrap_or(1920),
        altura: video["height"].as_u64().unwrap_or(1080),
        faixas,
        camera,
    })
}

/// Só a imagem da câmera, sem recomprimir: o player da tela toca uma faixa de vídeo por arquivo.
pub fn separar_camera(arquivo: &Path, destino: &Path) -> Result<(), String> {
    let tmp = destino.with_extension("tmp.mp4");
    let r = rodar(
        comando("ffmpeg")
            .args(["-v", "error", "-y", "-i"])
            .arg(arquivo)
            .args(["-map", "0:v:1", "-c", "copy", "-avoid_negative_ts", "make_zero", "-movflags", "+faststart"])
            .arg(&tmp),
        "ffmpeg",
    )
    .and_then(|_| fs::rename(&tmp, destino).map_err(|e| e.to_string()));
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

/// Uma tira só com todas as miniaturas lado a lado. Devolve quantas foram pedidas.
pub fn miniaturas(arquivo: &Path, info: &Info, destino: &Path) -> Result<u64, String> {
    let n = (info.duracao.ceil() as u64).clamp(1, 120);
    if destino.exists() {
        return Ok(n);
    }
    let tmp = destino.with_extension("tmp.jpg");
    let filtro = format!(
        "fps={n}/{:.6}:start_time=0:round=up,scale=112:63:force_original_aspect_ratio=increase,crop=112:63,tile={n}x1",
        info.duracao
    );
    rodar(
        comando("ffmpeg")
            .args(["-v", "error", "-y", "-skip_frame", "nokey", "-i"])
            .arg(arquivo)
            .args(["-map", "0:v:0", "-an", "-vf", &filtro, "-frames:v", "1", "-q:v", "4"])
            .arg(&tmp),
        "ffmpeg",
    )?;
    fs::rename(&tmp, destino).map_err(|e| e.to_string())?;
    Ok(n)
}

/// Picos do áudio (0 a 100), 10 por segundo, para desenhar a onda.
pub fn onda(arquivo: &Path, info: &Info) -> Result<Vec<u8>, String> {
    if info.faixas.is_empty() {
        return Ok(vec![]);
    }
    let bruto = rodar(
        comando("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(arquivo)
            .args(["-map", "0:a:0", "-ac", "1", "-ar", "8000", "-f", "s16le", "-"]),
        "ffmpeg",
    )?;
    Ok(bruto
        .chunks(800)
        .map(|c| {
            let pico = c
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs())
                .max()
                .unwrap_or(0);
            // Raiz quadrada: deixa visíveis os sons baixos sem estourar os altos.
            ((pico as f64 / 32768.0).sqrt() * 100.0) as u8
        })
        .collect())
}

/// Como o vídeo será comprimido para caber no limite.
#[derive(Clone, Debug, PartialEq)]
pub struct Plano {
    pub video_kbps: u64,
    pub audio_kbps: u64,
    pub altura: u64,
    pub fps30: bool,
}

/// Teto da taxa de vídeo, folgado para 1080p60.
const TETO_KBPS: u64 = 12_000;

pub fn planejar(info: &Info, segundos: f64, limite: u64) -> Result<Plano, String> {
    let total = limite as f64 * 8.0 * 0.97 / segundos / 1000.0;
    let audio = match (info.faixas.is_empty(), total) {
        (true, _) => 0.0,
        (_, t) if t < 900.0 => 64.0,
        (_, t) if t < 1800.0 => 96.0,
        _ => 128.0,
    };
    // Reserva para o índice do MP4, que cresce com a quantidade de quadros.
    let video = total * 0.99 - audio - 8.0;
    if video < 180.0 {
        return Err("Está longo demais para esse limite. Corte mais um pouco ou use o limite maior.".into());
    }
    let (altura, max30) = match video as u64 {
        5000.. => (1080, false),
        2200.. => (720, false),
        1100.. => (720, true),
        500.. => (480, true),
        _ => (360, true),
    };
    Ok(Plano {
        video_kbps: (video as u64).min(TETO_KBPS),
        audio_kbps: audio as u64,
        altura: altura.min(info.altura),
        fps30: max30 && info.fps() > 31.0,
    })
}

/// Quadro de capa para a lista, quando quem gravou não deixou um.
pub fn capa(arquivo: &Path, destino: &Path) -> Result<(), String> {
    rodar(
        comando("ffmpeg")
            .args(["-v", "error", "-y", "-ss", "1", "-i"])
            .arg(arquivo)
            .args(["-map", "0:v:0", "-frames:v", "1", "-vf", "scale=400:-2", "-q:v", "4"])
            .arg(destino),
        "ffmpeg",
    )
    .map(|_| ())
}

/// Quais faixas de áudio entram. `None`: como estão no arquivo. Lista: só essas, misturadas em uma.
type Sons<'a> = Option<&'a [usize]>;

fn filtro(info: &Info, trechos: &[(u64, u64)], faixas: usize, sons: Sons, plano: Option<&Plano>) -> String {
    let fps = info.fps();
    let mut f = String::new();
    let mut entradas = String::new();
    let mistura = sons.filter(|s| faixas > 0 && !s.is_empty());
    if let Some(s) = mistura {
        // Soma sem baixar o volume de ninguém; o limitador só segura os picos.
        f += &s.iter().map(|t| format!("[0:a:{t}]")).collect::<String>();
        f += &format!("amix=inputs={}:normalize=0,alimiter=limit=0.97:level=0,asplit={}", s.len(), trechos.len());
        f += &(0..trechos.len()).map(|i| format!("[m{i}]")).collect::<String>();
        f.push(';');
    }
    let taxa = format!("fps={}/{}:start_time=0", info.fps_num, info.fps_den);
    let camera = info.camera_em_pixels();
    if let Some([x, y, l, a]) = camera {
        // Põe a câmera antes de cortar: as duas imagens são cortadas juntas e não saem do tempo.
        f += &format!(
            "[0:v:0]{taxa}[jogo];[0:v:1]{taxa},scale={l}:{a}:flags=lanczos,setsar=1[cam];[jogo][cam]overlay={x}:{y},split={}",
            trechos.len()
        );
        f += &(0..trechos.len()).map(|i| format!("[c{i}]")).collect::<String>();
        f.push(';');
    }
    for (i, &(a, b)) in trechos.iter().enumerate() {
        let imagem = if camera.is_some() { format!("[c{i}]") } else { format!("[0:v:0]{taxa},") };
        // Corta por número de quadro, não por tempo: não há arredondamento.
        f += &format!(
            "{imagem}trim=start_frame={a}:end_frame={b},setpts=PTS-STARTPTS[v{i}];"
        );
        entradas += &format!("[v{i}]");
        let (s, e) = (a as f64 / fps, b as f64 / fps);
        let d = e - s;
        for t in 0..faixas {
            let origem = if mistura.is_some() { format!("[m{i}]") } else { format!("[0:a:{t}]") };
            f += &format!(
                "{origem}atrim=start={s:.6}:end={e:.6},asetpts=PTS-STARTPTS,apad=whole_dur={d:.6}"
            );
            // Rampa de 6 ms só nas emendas, para não dar estalo.
            if i > 0 {
                f += ",afade=t=in:d=0.006";
            }
            if i + 1 < trechos.len() {
                f += &format!(",afade=t=out:st={:.6}:d=0.006", (d - 0.006).max(0.0));
            }
            f += &format!("[a{i}_{t}];");
            entradas += &format!("[a{i}_{t}]");
        }
    }
    f += &format!("{entradas}concat=n={}:v=1:a={faixas}[vj]", trechos.len());
    for t in 0..faixas {
        f += &format!("[ao{t}]");
    }
    // Renumera depois da união: o áudio de um trecho pode ser um pouco mais longo que a imagem.
    f += &format!(";[vj]settb={1}/{0},setpts=N,fps={0}/{1}", info.fps_num, info.fps_den);
    if let Some(p) = plano {
        if p.fps30 {
            f += ",fps=30";
        }
        if p.altura < info.altura {
            f += &format!(",scale=-2:{}:flags=lanczos", p.altura);
        }
    }
    f + ",format=yuv420p[vo]"
}

fn exportar_passo(
    c: &mut Command,
    segundos: f64,
    faixa: (f64, f64),
    ctl: &Controle,
    avisar: &dyn Fn(f64),
) -> Result<(), String> {
    c.args(["-progress", "pipe:1", "-nostats"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut filho = c
        .spawn()
        .map_err(|e| nao_abriu("ffmpeg", e))?;
    let saida = filho.stdout.take().unwrap();
    let mut erros = filho.stderr.take().unwrap();
    let leitor = std::thread::spawn(move || {
        let mut t = Vec::new();
        let _ = erros.read_to_end(&mut t);
        String::from_utf8_lossy(&t).into_owned()
    });
    *ctl.filho.lock().unwrap() = Some(filho);
    if ctl.foi_cancelado() {
        ctl.cancelar();
    }
    for linha in BufReader::new(saida).lines().map_while(Result::ok) {
        if let Some(us) = linha
            .strip_prefix("out_time_us=")
            .and_then(|x| x.parse::<f64>().ok())
        {
            let p = (us / 1e6 / segundos).clamp(0.0, 1.0);
            avisar(faixa.0 + (faixa.1 - faixa.0) * p);
        }
    }
    let mut filho = ctl.filho.lock().unwrap().take().unwrap();
    let estado = filho.wait().map_err(|e| e.to_string())?;
    let texto = leitor.join().unwrap_or_default();
    if ctl.foi_cancelado() {
        return Err("cancelado".into());
    }
    if estado.success() {
        Ok(())
    } else {
        Err(format!("O FFmpeg falhou: {}", ultimas_linhas(&texto)))
    }
}

/// Nome livre na pasta: nunca grava por cima de um arquivo existente.
fn nome_livre(pasta: &Path, base: &str) -> PathBuf {
    let mut p = pasta.join(format!("{base}.mp4"));
    let mut n = 2;
    while p.exists() {
        p = pasta.join(format!("{base} ({n}).mp4"));
        n += 1;
    }
    p
}

pub fn validar(info: &Info, trechos: &[(u64, u64)]) -> Result<u64, String> {
    let mut antes = 0;
    let mut total = 0;
    for &(a, b) in trechos {
        if a < antes || b <= a || b > info.quadros {
            return Err("Os cortes não são válidos.".into());
        }
        antes = b;
        total += b - a;
    }
    if total == 0 {
        return Err("Não sobrou nada para exportar.".into());
    }
    Ok(total)
}

/// Exporta os trechos. Com `limite` (em bytes), comprime para o arquivo caber nele.
#[allow(clippy::too_many_arguments)]
pub fn exportar(
    arquivo: &Path,
    info: &Info,
    trechos: &[(u64, u64)],
    limite: Option<u64>,
    sons: Sons,
    sufixo: &str,
    pasta: &Path,
    ctl: &Controle,
    avisar: &dyn Fn(f64),
) -> Result<PathBuf, String> {
    let segundos = validar(info, trechos)? as f64 / info.fps();
    if sons.is_some_and(|s| s.iter().any(|&t| t >= info.faixas.len())) {
        return Err("Este clipe não tem essa faixa de som.".into());
    }
    fs::create_dir_all(pasta).map_err(|e| format!("Não consegui criar a pasta: {e}"))?;
    let nome = arquivo.file_stem().unwrap_or_default().to_string_lossy();
    let base = format!("{nome} - {sufixo}");
    let marca = format!("afterclutch-{}", std::process::id());
    let parcial = pasta.join(format!("{marca}.parcial.mp4"));
    let registro = std::env::temp_dir().join(&marca);

    let r = match limite {
        None => exportar_normal(arquivo, info, trechos, sons, segundos, &parcial, ctl, avisar),
        Some(l) => exportar_limitado(
            arquivo, info, trechos, sons, segundos, l, &parcial, &registro, ctl, avisar,
        ),
    };
    for fim in ["-0.log", "-0.log.mbtree"] {
        let _ = fs::remove_file(format!("{}{fim}", registro.display()));
    }
    if let Err(e) = r {
        let _ = fs::remove_file(&parcial);
        return Err(e);
    }
    let destino = nome_livre(pasta, &base);
    fs::rename(&parcial, &destino).map_err(|e| format!("Não consegui salvar: {e}"))?;
    Ok(destino)
}

/// O Ascent grava no arquivo o código do clipe na nuvem; o corte é outro vídeo e não pode levá-lo.
const SEM_MARCAS: [&str; 2] = ["-map_metadata", "-1"];

#[allow(clippy::too_many_arguments)]
fn exportar_normal(
    arquivo: &Path,
    info: &Info,
    trechos: &[(u64, u64)],
    sons: Sons,
    segundos: f64,
    saida: &Path,
    ctl: &Controle,
    avisar: &dyn Fn(f64),
) -> Result<(), String> {
    let mut c = comando("ffmpeg");
    c.args(["-v", "error", "-y", "-i"]).arg(arquivo);
    if trechos == [(0, info.quadros)] && sons.is_none() && info.camera_em_pixels().is_none() {
        // Nada foi cortado: copia sem recomprimir.
        c.args(["-map", "0:v:0", "-map", "0:a?", "-c", "copy"]);
    } else {
        let misturada = ["Tudo".to_string()];
        let nomes = match sons {
            None => &info.faixas[..],
            Some([]) => &[],
            Some(_) => &misturada[..],
        };
        c.args(["-filter_complex", &filtro(info, trechos, nomes.len(), sons, None)]);
        c.args(SEM_MARCAS);
        c.args(["-map", "[vo]"]);
        for (t, nome) in nomes.iter().enumerate() {
            c.args(["-map", &format!("[ao{t}]")]);
            c.args([format!("-metadata:s:a:{t}"), format!("handler_name={nome}")]);
        }
        c.args(["-c:v", "libx264", "-preset", "medium", "-crf", "18"]);
        // O áudio mais longo faria o último quadro se repetir.
        let total: u64 = trechos.iter().map(|(a, b)| b - a).sum();
        c.args(["-frames:v", &total.to_string()]);
        c.args(["-c:a", "aac", "-b:a", "192k"]);
    }
    c.args(["-movflags", "+faststart"]).arg(saida);
    exportar_passo(&mut c, segundos, (0.0, 1.0), ctl, avisar)
}

#[allow(clippy::too_many_arguments)]
fn exportar_limitado(
    arquivo: &Path,
    info: &Info,
    trechos: &[(u64, u64)],
    sons: Sons,
    segundos: f64,
    limite: u64,
    saida: &Path,
    registro: &Path,
    ctl: &Controle,
    avisar: &dyn Fn(f64),
) -> Result<(), String> {
    let mut plano = planejar(info, segundos, limite)?;
    // Só a primeira faixa (a mistura): o Discord toca apenas uma.
    let faixas = sons.map_or(info.faixas.len(), |s| s.len()).min(1);
    let mut duas_falharam = false;
    'tentativa: for _ in 0..6 {
        let taxa = format!("{}k", plano.video_kbps);
        // Trecho curto tem espaço de sobra: uma passada por qualidade, com a taxa como teto.
        // Também é a saída quando as duas passadas se perdem numa imagem simples demais.
        let passos: &[u8] = if duas_falharam || plano.video_kbps >= TETO_KBPS { &[0] } else { &[1, 2] };
        for &passo in passos {
            let mut c = comando("ffmpeg");
            c.args(["-v", "error", "-y", "-i"]).arg(arquivo);
            let usa = if passo == 1 { 0 } else { faixas };
            c.args(["-filter_complex", &filtro(info, trechos, usa, sons, Some(&plano))]);
            c.args(["-map", "[vo]", "-c:v", "libx264", "-preset", "medium"]);
            let fps = if plano.fps30 { 30.0 } else { info.fps() };
            c.args(["-frames:v", &((segundos * fps).round().max(1.0) as u64).to_string()]);
            if passo == 0 {
                let folga = format!("{}k", plano.video_kbps * 2);
                c.args(["-crf", "18", "-maxrate", &taxa, "-bufsize", &folga]);
            } else {
                c.args(["-b:v", &taxa, "-pass", &passo.to_string(), "-passlogfile"]).arg(registro);
            }
            if passo == 1 {
                c.args(["-f", "null", "NUL"]);
            } else {
                if faixas > 0 {
                    c.args(["-map", "[ao0]", "-c:a", "aac", "-b:a"]);
                    c.arg(format!("{}k", plano.audio_kbps));
                }
                c.args(SEM_MARCAS);
                c.args(["-movflags", "+faststart"]).arg(saida);
            }
            let parte = [(0.0, 1.0), (0.0, 0.4), (0.4, 1.0)][passo as usize];
            if let Err(e) = exportar_passo(&mut c, segundos, parte, ctl, avisar) {
                if passo == 0 || ctl.foi_cancelado() {
                    return Err(e);
                }
                duas_falharam = true;
                continue 'tentativa;
            }
        }
        let tamanho = fs::metadata(saida).map_err(|e| e.to_string())?.len();
        if tamanho <= limite {
            return Ok(());
        }
        // Passou muito: a imagem é difícil de comprimir nesse tamanho, então desce um degrau.
        if tamanho as f64 > limite as f64 * 1.08 {
            plano.altura = [720, 480, 360, 240]
                .into_iter()
                .find(|&h| h < plano.altura)
                .unwrap_or(plano.altura);
            plano.fps30 = info.fps() > 31.0;
        }
        // Sempre tenta de novo com a taxa na proporção do que sobrou.
        plano.video_kbps =
            (plano.video_kbps as f64 * (limite as f64 / tamanho as f64).max(0.7) * 0.96) as u64;
    }
    Err("Não consegui deixar dentro do limite. Corte mais um pouco.".into())
}

#[cfg(test)]
mod testes {
    use super::*;

    fn pasta(nome: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("afterclutch-teste-{nome}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    /// Vídeo em que o brilho de cada quadro diz o segundo a que ele pertence.
    fn amostra(p: &Path) -> PathBuf {
        let f = p.join("amostra.mp4");
        rodar(
            comando("ffmpeg")
                .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
                .arg("color=black:s=320x180:r=60:d=6,geq=lum='40+30*floor(N/60)':cb=128:cr=128")
                .args(["-f", "lavfi", "-i", "sine=440:d=6", "-f", "lavfi", "-i", "sine=880:d=6"])
                .args(["-map", "0", "-map", "1", "-map", "2", "-c:v", "libx264", "-qp", "4", "-g", "60"])
                .args(["-c:a", "aac", "-metadata", "comment=codigo-do-original"])
                .arg(&f),
            "ffmpeg",
        )
        .unwrap();
        f
    }

    fn tem_marca(f: &Path) -> bool {
        String::from_utf8_lossy(&fs::read(f).unwrap()).contains("codigo-do-original")
    }

    fn brilhos(f: &Path) -> Vec<u8> {
        rodar(
            comando("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(f)
                .args(["-vf", "scale=1:1,format=gray", "-f", "rawvideo", "-"]),
            "ffmpeg",
        )
        .unwrap()
    }

    #[test]
    fn tira_o_meio_no_quadro_exato() {
        let p = pasta("meio");
        let f = amostra(&p);
        let info = ler(&f).unwrap();
        assert_eq!((info.quadros, info.faixas.len()), (360, 2));
        // Tira os segundos 2 e 3, e deixa o começo e o fim.
        let ctl = Controle::default();
        let s = exportar(&f, &info, &[(0, 119), (241, 358)], None, None, "teste", &p, &ctl, &|_| {}).unwrap();
        let r = ler(&s).unwrap();
        assert_eq!((r.quadros, r.faixas.len()), (236, 2));
        let b = brilhos(&s);
        let nivel: Vec<i32> = b.iter().map(|&x| x as i32).collect();
        assert_eq!(nivel.len(), 236);
        let o = brilhos(&f);
        for (i, x) in nivel.iter().enumerate() {
            let origem = if i < 119 { i } else { i + 122 };
            assert!((x - o[origem] as i32).abs() <= 3, "quadro {i}: {x} x {}", o[origem]);
        }
        // Segunda exportação não apaga a primeira.
        let s2 = exportar(&f, &info, &[(0, 60)], None, None, "teste", &p, &ctl, &|_| {}).unwrap();
        assert_ne!(s, s2);
        assert!(s.exists());
        let s3 = exportar(&f, &info, &[(0, 60)], Some(2_000_000), None, "teste", &p, &ctl, &|_| {}).unwrap();
        assert!(tem_marca(&f) && !tem_marca(&s) && !tem_marca(&s3));
        assert_eq!(ler(&s3).unwrap().quadros, 60);
        // Imagem lisa e taxa média: as duas passadas podem falhar, a exportação não.
        let s4 = exportar(&f, &info, &[(0, 180), (190, 358)], Some(2_000_000), None, "teste", &p, &ctl, &|_| {}).unwrap();
        assert_eq!(ler(&s4).unwrap().quadros, 348);
        let _ = fs::remove_dir_all(&p);
    }

    /// Força de um tom puro (Hz) na primeira faixa.
    fn tom(f: &Path, hz: f64) -> f64 {
        let b = rodar(
            comando("ffmpeg").args(["-v", "error", "-i"]).arg(f).args(["-map", "0:a:0", "-ac", "1", "-ar", "8000", "-f", "s16le", "-"]),
            "ffmpeg",
        )
        .unwrap();
        let (mut s, mut c, mut n) = (0.0, 0.0, 0.0);
        for (i, x) in b.chunks_exact(2).enumerate() {
            let v = i16::from_le_bytes([x[0], x[1]]) as f64;
            let a = i as f64 / 8000.0 * hz * std::f64::consts::TAU;
            (s, c, n) = (s + v * a.sin(), c + v * a.cos(), n + 1.0);
        }
        (s * s + c * c).sqrt() / n
    }

    #[test]
    fn so_os_sons_escolhidos_entram() {
        let p = pasta("sons");
        let f = amostra(&p); // faixa 0: 440 Hz, faixa 1: 880 Hz
        let info = ler(&f).unwrap();
        let ctl = Controle::default();
        let sai = |t: &[(u64, u64)], l, s: &[usize]| exportar(&f, &info, t, l, Some(s), "teste", &p, &ctl, &|_| {}).unwrap();
        // Um pedaço só: sem emenda, o tom fica em fase e dá para medir.
        for limite in [None, Some(2_000_000)] {
            let s = sai(&[(0, 120)], limite, &[1]);
            assert_eq!(ler(&s).unwrap().faixas.len(), 1);
            assert!(tom(&s, 880.0) > 500.0 && tom(&s, 440.0) < 50.0);
            let s = sai(&[(0, 120)], limite, &[0, 1]);
            assert!(tom(&s, 880.0) > 500.0 && tom(&s, 440.0) > 500.0);
            let s = sai(&[(0, 60), (120, 200)], limite, &[0, 1]);
            assert_eq!(ler(&s).unwrap().quadros, 140);
            assert!(ler(&sai(&[(0, 60)], limite, &[])).unwrap().faixas.is_empty());
        }
        assert!(exportar(&f, &info, &[(0, 60)], None, Some(&[2]), "teste", &p, &ctl, &|_| {}).is_err());
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn respeita_o_limite() {
        let p = pasta("limite");
        let f = p.join("ruido.mp4");
        // Ruído é o pior caso para comprimir.
        rodar(
            comando("ffmpeg")
                .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
                .arg("testsrc2=s=1280x720:r=60:d=8,noise=alls=40:allf=t")
                .args(["-f", "lavfi", "-i", "anoisesrc=d=8", "-c:v", "libx264", "-preset", "ultrafast"])
                .args(["-crf", "20", "-c:a", "aac"])
                .arg(&f),
            "ffmpeg",
        )
        .unwrap();
        let info = ler(&f).unwrap();
        let limite = 2_000_000;
        let ctl = Controle::default();
        let s = exportar(&f, &info, &[(0, 200), (260, 480)], Some(limite), None, "teste", &p, &ctl, &|_| {}).unwrap();
        let t = fs::metadata(&s).unwrap().len();
        assert!(t <= limite && t > limite / 2, "tamanho {t}");
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn camera_entra_onde_foi_posta_e_no_tempo_certo() {
        let p = pasta("camera");
        let f = p.join("com camera.mp4");
        // Jogo preto; a câmera começa em 0,5 s e fica branca exatamente aos 3 s do clipe.
        rodar(
            comando("ffmpeg")
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", "color=black:s=640x360:r=60:d=6"])
                .args(["-itsoffset", "0.5", "-f", "lavfi", "-i"])
                .arg("color=gray:s=320x180:r=30:d=5.5,geq=lum='if(gte(N,75),235,120)':cb=128:cr=128")
                .args(["-f", "lavfi", "-i", "sine=440:d=6", "-map", "0", "-map", "2", "-map", "1", "-c:v", "libx264"])
                .args(["-qp", "4", "-c:a", "aac", "-metadata:s:v:1", "handler_name=Camera"])
                .arg(&f),
            "ffmpeg",
        )
        .unwrap();
        let mut info = ler(&f).unwrap();
        let c = info.camera.clone().unwrap();
        assert!((c.largura, c.altura) == (320, 180) && (c.inicio - 0.5).abs() < 0.04, "{c:?}");
        let so_ela = p.join("camera.mp4");
        separar_camera(&f, &so_ela).unwrap();
        let s = ler(&so_ela).unwrap();
        assert!((s.largura, s.quadros) == (320, 165) && s.faixas.is_empty(), "{s:?}");
        let ctl = Controle::default();
        // Sem posição, sai só o jogo.
        let s = exportar(&f, &info, &[(0, 360)], None, None, "teste", &p, &ctl, &|_| {}).unwrap();
        assert!(ler(&s).unwrap().camera.is_none() && brilhos(&s).iter().all(|&x| x < 5));
        info.camera.as_mut().unwrap().lugar = Some(Lugar { x: 0.7, y: 0.9, l: 0.25 });
        assert_eq!(info.camera_em_pixels(), Some([448, 270, 160, 90]));
        let em = |f: &Path, corte: &str| {
            rodar(
                comando("ffmpeg").args(["-v", "error", "-i"]).arg(f)
                    .args(["-vf", &format!("scale=640:360,crop={corte},scale=1:1:flags=area,format=gray"), "-f", "rawvideo", "-"]),
                "ffmpeg",
            )
            .unwrap()
        };
        for limite in [None, Some(2_000_000)] {
            // Tira o segundo 1 ao 2: o branco passa dos 3 s para os 2 s.
            let s = exportar(&f, &info, &[(0, 60), (120, 360)], limite, None, "teste", &p, &ctl, &|_| {}).unwrap();
            let r = ler(&s).unwrap();
            assert!(r.quadros == 300 && r.camera.is_none() && r.faixas.len() == 1);
            let dentro = em(&s, "140:70:458:280");
            assert!(dentro[..119].iter().all(|x| (100..150).contains(x)) && dentro[121..].iter().all(|&x| x > 220));
            assert!(em(&s, "400:200:10:10").iter().all(|&x| x < 5));
        }
        // Clipe inteiro com a câmera ligada também precisa juntar as duas.
        let s = exportar(&f, &info, &[(0, 360)], None, None, "teste", &p, &ctl, &|_| {}).unwrap();
        assert!(ler(&s).unwrap().quadros == 360 && em(&s, "140:70:458:280")[300] > 220);
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn recusa_cortes_invalidos() {
        let info = Info {
            duracao: 10.0, quadros: 600, fps_num: 60, fps_den: 1,
            largura: 1920, altura: 1080, faixas: vec!["Master".into()], camera: None,
        };
        assert!(validar(&info, &[]).is_err());
        assert!(validar(&info, &[(0, 700)]).is_err());
        assert!(validar(&info, &[(100, 200), (150, 300)]).is_err());
        assert_eq!(validar(&info, &[(0, 100), (200, 300)]), Ok(200));
        assert!(planejar(&info, 4000.0, 20_000_000).is_err());
        assert_eq!(planejar(&info, 54.0, 20_000_000).unwrap().altura, 720);
    }
}
