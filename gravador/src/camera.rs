//! A webcam, para quem liga essa opção. De fábrica, entra na própria imagem, no lugar escolhido nos ajustes. No modo
//! separado, vira uma segunda faixa de vídeo do arquivo, e o lugar é escolhido no editor. Sem a opção ligada, nada
//! daqui roda: nem a câmera acende, nem um segundo codificador é aberto. Usa o próprio Windows (Media Foundation),
//! então serve para qualquer câmera que ele reconheça, inclusive o celular.
//!
//! Muitas câmeras não aceitam ser abertas duas vezes. Clipes, gravação, live e prévia usam a mesma leitura: a câmera
//! acende com o primeiro que precisar dela e apaga com o último.

use crate::capture;
use crate::clock::{self, SECOND};
use crate::encoder::{EncoderSettings, H264Encoder, pack};
use crate::mostrar::Uso;
use crate::ring::{Ring, VideoFormat};
use crate::rt::{Mutex, Result, error};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::core::{GUID, PWSTR};

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
/// Lado maior da imagem: ela aparece pequena no clipe.
const LADO: u32 = 1280;
const TEXTURAS: usize = 4;

pub struct Camera {
    pub id: String,
    pub nome: String,
}

fn texto(a: &IMFActivate, chave: &GUID) -> Option<String> {
    unsafe {
        let (mut p, mut n) = (PWSTR::null(), 0);
        a.GetAllocatedString(chave, &mut p, &mut n).ok()?;
        let t = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        t
    }
}

/// As câmeras ligadas ao PC. Só pergunta ao Windows: nenhuma é acesa.
fn ligadas() -> Result<Vec<(Camera, IMFActivate)>> {
    unsafe {
        let mut a = None;
        MFCreateAttributes(&mut a, 1)?;
        let a = a.unwrap();
        a.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)?;
        let (mut lista, mut n) = (std::ptr::null_mut(), 0);
        MFEnumDeviceSources(&a, &mut lista, &mut n)?;
        let mut v = Vec::new();
        for i in 0..n as usize {
            if let Some(x) = std::ptr::read(lista.add(i)) {
                let id = texto(&x, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK).unwrap_or_default();
                let nome = texto(&x, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME).unwrap_or_else(|| "Câmera".into());
                v.push((Camera { id, nome }, x));
            }
        }
        if !lista.is_null() {
            CoTaskMemFree(Some(lista as _));
        }
        Ok(v)
    }
}

pub fn listar() -> Vec<Camera> {
    ligadas().unwrap_or_default().into_iter().map(|(c, _)| c).collect()
}

/// A câmera aberta. Ao sair de uso, apaga a luz dela.
struct Fonte {
    leitor: IMFSourceReader,
    origem: Option<IMFMediaSource>,
    /// Só no teste: quando o vídeo começou e quanto já repetiu.
    inicio: i64,
    volta: i64,
}

impl Drop for Fonte {
    fn drop(&mut self) {
        if let Some(o) = &self.origem {
            let _ = unsafe { o.Shutdown() };
        }
        LEITURA.lock().quadro = None;
    }
}

impl Fonte {
    /// O próximo quadro e a hora dele no relógio da câmera.
    fn ler(&mut self) -> Result<Option<(i64, IMFSample)>> {
        let (mut marcas, mut hora, mut amostra) = (0, 0, None);
        unsafe { self.leitor.ReadSample(VIDEO, 0, None, Some(&mut marcas), Some(&mut hora), Some(&mut amostra))? };
        if marcas & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
            return Err(error("a câmera parou de responder"));
        }
        if marcas & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            if de_mentira().is_none() {
                return Err(error("a câmera foi desligada"));
            }
            self.volta = clock::now() - self.inicio;
            unsafe { self.leitor.SetCurrentPosition(&GUID::zeroed(), &0i64.into())? };
            return Ok(None);
        }
        let Some(amostra) = amostra else { return Ok(None) };
        if de_mentira().is_some() {
            // Um arquivo entrega tudo de uma vez: segura até a hora de cada quadro.
            hora += self.volta;
            std::thread::sleep(std::time::Duration::from_nanos((self.inicio + hora - clock::now()).max(0) as u64 * 100));
        }
        Ok(Some((hora, amostra)))
    }
}

/// Empresta os bytes da imagem (NV12).
fn com_bytes(amostra: &IMFSample, tamanho: usize, usar: impl FnOnce(&[u8])) -> Result<()> {
    unsafe {
        let b = amostra.ConvertToContiguousBuffer()?;
        let (mut p, mut n) = (std::ptr::null_mut(), 0);
        b.Lock(&mut p, None, Some(&mut n))?;
        let inteiro = n as usize >= tamanho;
        if inteiro {
            usar(std::slice::from_raw_parts(p, tamanho));
        }
        b.Unlock()?;
        if inteiro { Ok(()) } else { Err(error("a câmera mandou uma imagem incompleta")) }
    }
}

/// O quadro mais novo da webcam. Cada captura cola o dela por cima do jogo.
pub static ULTIMA: Mutex<Quadro> = Mutex::new(Quadro { numero: 0, pts: 0, fps: 0, largura: 0, altura: 0, bytes: Vec::new() });

/// Imagem em NV12. Número zero: não há imagem.
pub struct Quadro {
    pub numero: u32,
    pts: i64,
    fps: u32,
    pub largura: u32,
    pub altura: u32,
    pub bytes: Vec<u8>,
}

/// Canto de cima à esquerda e largura, de 0 a 1. Vale na hora, sem recomeçar a gravação.
/// Vazio: embaixo, à direita.
pub type Lugar = Option<(f64, f64, f64)>;
static LUGARES: Mutex<[Lugar; 3]> = Mutex::new([None; 3]);
static NA_IMAGEM: [AtomicBool; 3] = [const { AtomicBool::new(false) }; 3];

pub fn lugar(u: Uso) -> Lugar {
    LUGARES.lock()[u as usize]
}

/// A webcam entra na imagem deste? Lido a cada quadro: liga e desliga sem parar nada.
pub fn na_imagem(u: Uso) -> bool {
    NA_IMAGEM[u as usize].load(Ordering::Relaxed)
}

pub fn definir(u: Uso, dentro: bool, lugar: Lugar) {
    LUGARES.lock()[u as usize] = lugar;
    NA_IMAGEM[u as usize].store(dentro, Ordering::Relaxed);
}

/// Esquerda, topo, direita e base em pixels. A mesma conta da prévia (`posicao`, na tela), em números pares,
/// porque a cor do vídeo é guardada de dois em dois pixels.
pub fn onde(lugar: Lugar, (cl, ca): (u32, u32), (l, a): (u32, u32)) -> (i32, i32, i32, i32) {
    let (tela, camera) = (l as f64 / a as f64, cl as f64 / ca as f64);
    let altura = |v: f64| v * tela / camera;
    let maior = (1.0 / altura(1.0)).min(0.6);
    let (x, y, v) = lugar.unwrap_or((1.0, 1.0, 0.22));
    let v = v.min(maior).max(0.08);
    let borda = if lugar.is_none() { 0.02 } else { 0.0 };
    let x = x.min(1.0 - v - borda).max(0.0);
    let y = y.min(1.0 - altura(v) - borda * tela).max(0.0);
    let par = |v: f64, fim: u32| ((v * fim as f64 / 2.0).round() as i32 * 2).clamp(0, fim as i32);
    (par(x, l), par(y, a), par(x + v, l), par(y + altura(v), a))
}

/// A leitura da câmera, uma só para o programa todo.
struct Leitura {
    id: String,
    /// Último pedido da tela de ajustes. Sem pedido por 2 segundos, ela não conta mais.
    pedido: i64,
    quer: bool,
    numero: u32,
    /// Largura e altura (u16), número (u32) e a imagem em RGBA.
    quadro: Option<Arc<Vec<u8>>>,
    /// "ok" ou por que não há imagem. Vazio: ainda abrindo.
    estado: &'static str,
}

static LEITURA: Mutex<Leitura> = Mutex::new(Leitura { id: String::new(), pedido: i64::MIN / 2, quer: false, numero: 0, quadro: None, estado: "" });
/// Quantas capturas precisam dela.
static USANDO: AtomicUsize = AtomicUsize::new(0);
static ABERTA: AtomicBool = AtomicBool::new(false);

fn precisa() -> bool {
    USANDO.load(Ordering::Relaxed) > 0 || clock::now() - LEITURA.lock().pedido < 2 * SECOND
}

fn acordar() {
    if !ABERTA.swap(true, Ordering::AcqRel) {
        std::thread::spawn(linha);
    }
}

/// A câmera fica aberta enquanto isto existir.
pub struct Ligada(());

impl Ligada {
    pub fn nova() -> Self {
        USANDO.fetch_add(1, Ordering::Relaxed);
        acordar();
        Self(())
    }
}

impl Drop for Ligada {
    fn drop(&mut self) {
        USANDO.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A câmera escolhida. Trocar fecha uma e abre a outra, sem parar o que está gravando.
pub fn escolher(id: &str) {
    let mut l = LEITURA.lock();
    if l.id != id {
        (l.id, l.estado) = (id.into(), "");
    }
}

/// "ok" ou o motivo de não haver imagem.
pub fn estado() -> &'static str {
    if USANDO.load(Ordering::Relaxed) > 0 { LEITURA.lock().estado } else { "" }
}

/// Metade do tamanho, em cores de tela.
fn reduzir(nv12: &[u8], larg: usize, alt: usize, numero: u32) -> Vec<u8> {
    let (l, a) = (larg / 2, alt / 2);
    let mut v = Vec::with_capacity(8 + l * a * 4);
    v.extend_from_slice(&(l as u16).to_le_bytes());
    v.extend_from_slice(&(a as u16).to_le_bytes());
    v.extend_from_slice(&numero.to_le_bytes());
    let (claro, cor) = nv12.split_at(larg * alt);
    for y in 0..a {
        let (c, b) = (&claro[y * 2 * larg..][..larg], &claro[(y * 2 + 1) * larg..][..larg]);
        let uv = &cor[y * larg..][..larg];
        for x in (0..l * 2).step_by(2) {
            let soma = c[x] as i32 + c[x + 1] as i32 + b[x] as i32 + b[x + 1] as i32;
            let (k, u, w) = ((soma - 64) * 298, uv[x] as i32 - 128, uv[x + 1] as i32 - 128);
            let cor = |d: i32| ((k + d) >> 10).clamp(0, 255) as u8;
            v.extend_from_slice(&[cor(1836 * w), cor(-218 * u - 546 * w), cor(2163 * u), 255]);
        }
    }
    v
}

/// Só faz a conta quando a tela está esperando uma imagem.
fn mostrar(nv12: &[u8], larg: u32, alt: u32) {
    let numero = {
        let mut p = LEITURA.lock();
        if !std::mem::take(&mut p.quer) {
            return;
        }
        p.numero += 1;
        p.numero
    };
    let q = Arc::new(reduzir(nv12, larg as usize, alt as usize, numero));
    let mut p = LEITURA.lock();
    p.quadro = Some(q);
}

/// A imagem mais nova depois da número `visto`, para escolher o lugar da webcam nos ajustes. No erro, o texto para a
/// tela (vazio: ainda abrindo).
pub fn previa(visto: u32) -> std::result::Result<Arc<Vec<u8>>, &'static str> {
    {
        let mut p = LEITURA.lock();
        (p.pedido, p.quer) = (clock::now(), true);
    }
    acordar();
    for _ in 0..80 {
        {
            let p = LEITURA.lock();
            match &p.quadro {
                Some(q) if p.numero > visto && q[4..8] != visto.to_le_bytes() => return Ok(q.clone()),
                _ if !matches!(p.estado, "" | "ok") => return Err(p.estado),
                _ => {}
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(8));
    }
    Err("")
}

/// A linha da câmera. Se ela for desligada no meio do jogo, espera voltar: a gravação não para por isso.
fn linha() {
    crate::preparar();
    let mut falhas = 0;
    loop {
        while precisa() {
            let id = LEITURA.lock().id.clone();
            let r = ler_sempre(&id);
            {
                let mut q = ULTIMA.lock();
                (q.numero, q.bytes) = (0, Vec::new());
            }
            let Err(e) = r else { continue };
            falhas += 1;
            if falhas == 1 {
                log!("camera: {e}");
            }
            LEITURA.lock().estado = motivo(&e);
            for _ in 0..30 {
                if !precisa() || LEITURA.lock().id != id {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        LEITURA.lock().estado = "";
        ABERTA.store(false, Ordering::Release);
        // Alguém pode ter pedido a câmera bem agora.
        if !precisa() || ABERTA.swap(true, Ordering::AcqRel) {
            break;
        }
    }
    crate::devolver_memoria();
}

fn ler_sempre(id: &str) -> Result<()> {
    let mut fonte = abrir(id)?;
    let (larg, alt, fps) = preparar(&fonte.leitor)?;
    log!("camera: {larg}x{alt} a {fps} fps");
    let (mut relogio, mut numero) = (Relogio::default(), 0u32);
    while precisa() && LEITURA.lock().id == id {
        let Some((hora, amostra)) = fonte.ler()? else { continue };
        let pts = relogio.acertar(hora, clock::now());
        com_bytes(&amostra, (larg * alt * 3 / 2) as usize, |b| {
            {
                let mut q = ULTIMA.lock();
                q.bytes.clear();
                q.bytes.extend_from_slice(b);
                numero = numero.wrapping_add(1).max(1);
                (q.largura, q.altura, q.fps, q.pts, q.numero) = (larg, alt, fps, pts, numero);
            }
            mostrar(b, larg, alt);
        })?;
        LEITURA.lock().estado = "ok";
    }
    Ok(())
}

fn motivo(e: &windows::core::Error) -> &'static str {
    if e.code() == E_ACCESSDENIED {
        "O Windows está bloqueando a câmera. Libere em Configurações do Windows > Privacidade > Câmera."
    } else {
        "A câmera não abriu. Veja se ela está ligada e se outro programa não está usando."
    }
}

/// Só no teste, sem câmera no PC: um vídeo faz o papel dela.
fn de_mentira() -> Option<std::ffi::OsString> {
    std::env::var_os("CORTA_CAMERA").filter(|_| cfg!(debug_assertions))
}

fn abrir(id: &str) -> Result<Fonte> {
    unsafe {
        let mut a = None;
        MFCreateAttributes(&mut a, 1)?;
        let a = a.unwrap();
        // Converte o formato da câmera (MJPG, YUY2...) para o que o codificador aceita.
        a.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        if let Some(p) = de_mentira() {
            let p = windows::core::HSTRING::from(p.as_os_str());
            return Ok(Fonte { leitor: MFCreateSourceReaderFromURL(&p, &a)?, origem: None, inicio: clock::now(), volta: 0 });
        }
        let mut todas = ligadas()?;
        // A escolhida ou, se ela não está ligada, a primeira que houver.
        let i = todas.iter().position(|(c, _)| c.id == id).unwrap_or(0);
        if todas.is_empty() {
            return Err(error("nenhuma câmera ligada"));
        }
        let (c, x) = todas.swap_remove(i);
        log!("camera: abrindo {}", c.nome);
        let origem: IMFMediaSource = x.ActivateObject()?;
        match MFCreateSourceReaderFromMediaSource(&origem, &a) {
            Ok(leitor) => Ok(Fonte { leitor, origem: Some(origem), inicio: 0, volta: 0 }),
            Err(e) => {
                let _ = origem.Shutdown();
                Err(e)
            }
        }
    }
}

/// Quanto maior, melhor: até 1280 de lado e perto de 30 quadros por segundo.
fn nota(l: u32, a: u32, fps: u32) -> i64 {
    let area = l as i64 * a as i64;
    let tamanho = if l.max(a) <= LADO { area } else { LADO as i64 * LADO as i64 / 2 - area / 8 };
    let ritmo = match fps {
        24..=31 => 4,
        32.. => 3,
        15..=23 => 1,
        _ => 0,
    };
    ritmo * 10_000_000 + tamanho
}

/// Escolhe o melhor modo da câmera e pede a imagem pronta para o codificador.
fn preparar(l: &IMFSourceReader) -> Result<(u32, u32, u32)> {
    unsafe {
        let mut melhor: Option<(i64, IMFMediaType, u32, u32, u32)> = None;
        for i in 0.. {
            let Ok(t) = l.GetNativeMediaType(VIDEO, i) else { break };
            let (Ok(d), taxa) = (t.GetUINT64(&MF_MT_FRAME_SIZE), t.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(pack(30, 1))) else { continue };
            let (larg, alt) = ((d >> 32) as u32, d as u32);
            let fps = ((taxa >> 32) as f64 / (taxa as u32).max(1) as f64).round() as u32;
            let n = nota(larg, alt, fps);
            if larg > 0 && alt > 0 && melhor.as_ref().is_none_or(|m| n > m.0) {
                melhor = Some((n, t, larg, alt, fps.clamp(5, 60)));
            }
        }
        let (_, t, larg, alt, fps) = melhor.ok_or_else(|| error("a câmera não informou nenhum formato"))?;
        l.SetCurrentMediaType(VIDEO, None, &t)?;
        // Câmera que só tem modos grandes encolhe para caber.
        let maior = larg.max(alt).max(LADO);
        let par = |v: u32| (v * LADO / maior).max(2) & !1;
        let (larg, alt) = (par(larg), par(alt));
        let s = MFCreateMediaType()?;
        s.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        s.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        s.SetUINT64(&MF_MT_FRAME_SIZE, pack(larg, alt))?;
        s.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        s.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        s.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        s.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        l.SetCurrentMediaType(VIDEO, None, &s)?;
        Ok((larg, alt, fps))
    }
}

/// Passa o tempo da câmera para o relógio da gravação. A hora em que cada quadro chega treme; a
/// marcada pela câmera, não: vale a dela, com a menor espera vista até agora.
#[derive(Default)]
struct Relogio {
    diferenca: Option<i64>,
    ultimo: i64,
}

impl Relogio {
    fn acertar(&mut self, marca: i64, agora: i64) -> i64 {
        let d = agora - marca;
        let atual = match self.diferenca {
            // Pulou muito: a câmera recomeçou a contar.
            Some(x) if (d - x).abs() < SECOND / 4 => x.min(d),
            _ => d,
        };
        self.diferenca = Some(atual);
        self.ultimo = (marca + atual).max(self.ultimo + 1);
        self.ultimo
    }
}

/// A faixa separada: comprime a imagem da câmera e guarda ao lado da do jogo.
pub fn faixa(anel: Arc<Mutex<Ring>>, parar: Arc<AtomicBool>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    while !parar.load(Ordering::Relaxed) {
        if let Err(e) = comprimir(&anel, &parar) {
            log!("camera: a faixa parou: {e}");
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
}

fn comprimir(anel: &Mutex<Ring>, parar: &AtomicBool) -> Result<()> {
    let espera = || std::thread::sleep(std::time::Duration::from_millis(4));
    let (larg, alt, fps) = loop {
        {
            let q = ULTIMA.lock();
            if q.numero > 0 {
                break (q.largura, q.altura, q.fps);
            }
        }
        if parar.load(Ordering::Relaxed) {
            return Ok(());
        }
        espera();
    };
    let (device, context, luid) = capture::dispositivo()?;
    // Perto de 4 Mbps em 720p a 30 quadros.
    let bitrate = ((larg * alt) as f64 * fps.min(30) as f64 * 0.145).clamp(1_500_000.0, 5_000_000.0) as u32;
    // Um quadro inteiro a cada meio segundo: é o máximo que a câmera pode faltar no começo do clipe.
    let ajuste = EncoderSettings { width: larg, height: alt, fps, bitrate, gop: (fps / 2).max(1), firme: false };
    let mut codificador = H264Encoder::new(&device, luid, &ajuste)?;
    let texturas: Vec<ID3D11Texture2D> = (0..TEXTURAS)
        .map(|_| {
            capture::texture(&device, larg, alt, DXGI_FORMAT_NV12, D3D11_BIND_VIDEO_ENCODER)
                .or_else(|_| capture::texture(&device, larg, alt, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET))
        })
        .collect::<Result<_>>()?;
    let cabecalho = codificador.sequence_header().unwrap_or_default();
    anel.lock().set_camera(VideoFormat { width: larg, height: alt, fps, seq_header: cabecalho });
    log!("camera: faixa separada, {} kbps", bitrate / 1000);

    let mut ao_sair = |p| anel.lock().push_camera(p);
    let mut ao_mudar = |s| anel.lock().update_camera_header(s);
    let (mut visto, mut vez) = (0, 0);
    while !parar.load(Ordering::Relaxed) {
        codificador.poll(&mut ao_sair, &mut ao_mudar)?;
        let pts = {
            let q = ULTIMA.lock();
            // Com a placa ocupada, espera um pouco; se não der, este quadro fica de fora.
            if q.numero == visto || q.numero == 0 || !codificador.wants_input() {
                None
            } else if (q.largura, q.altura) != (larg, alt) {
                // Outra câmera.
                return Ok(());
            } else {
                visto = q.numero;
                unsafe { context.UpdateSubresource(&texturas[vez], 0, None, q.bytes.as_ptr() as _, larg, 0) };
                Some(q.pts)
            }
        };
        match pts {
            Some(pts) => {
                codificador.submit(&texturas[vez], pts, SECOND / fps as i64)?;
                vez = (vez + 1) % TEXTURAS;
            }
            None => espera(),
        }
    }
    Ok(())
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn prefere_720p_a_30() {
        let modos = [(640, 480, 30), (1280, 720, 10), (1280, 720, 30), (1920, 1080, 30), (1280, 720, 60), (320, 240, 30)];
        assert_eq!(modos.into_iter().max_by_key(|&(l, a, f)| nota(l, a, f)), Some((1280, 720, 30)));
        // Celular em pé, e câmera que só tem modo grande.
        assert!(nota(720, 1280, 30) > nota(480, 640, 30) && nota(1920, 1080, 30) > nota(3840, 2160, 30));
        assert!(nota(640, 480, 30) > nota(1920, 1080, 5));
    }

    #[test]
    fn previa_com_as_cores_certas() {
        // Branco, preto e vermelho puros em BT.709 de vídeo; 4x2, uma cor por par de colunas.
        let nv12 = |y: u8, u: u8, v: u8| [vec![y; 8], vec![u, v, u, v]].concat();
        for (cor, certa) in [((235, 128, 128), [255, 255, 255]), ((16, 128, 128), [0, 0, 0]), ((63, 102, 240), [255, 0, 0])] {
            let r = reduzir(&nv12(cor.0, cor.1, cor.2), 4, 2, 7);
            assert_eq!((&r[..8], r.len()), (&[2, 0, 1, 0, 7, 0, 0, 0][..], 16));
            assert!((0..3).all(|i| r[8 + i].abs_diff(certa[i]) <= 3), "{:?} {certa:?}", &r[8..]);
        }
    }

    #[test]
    fn webcam_no_lugar_da_previa() {
        let hd = (1920, 1080);
        // Sem escolha: embaixo, à direita, com a mesma folga nos dois lados.
        assert_eq!(onde(None, (1280, 720), hd), (1460, 804, 1882, 1042));
        assert_eq!(onde(Some((0.0, 0.0, 0.5)), (1280, 720), hd), (0, 0, 960, 540));
        // 4:3 e em pé cabem inteiras, mesmo pedindo demais.
        assert_eq!(onde(Some((0.9, 0.9, 0.6)), (1280, 960), hd), (768, 216, 1920, 1080));
        let (e, c, d, b) = onde(Some((0.5, 0.5, 0.6)), (720, 1280), hd);
        assert!(c == 0 && b == 1080 && (d - e - 608).abs() <= 2);
    }

    #[test]
    fn cada_um_com_o_lugar_e_a_chave_dele() {
        definir(Uso::Gravacao, true, Some((0.1, 0.2, 0.3)));
        assert!(na_imagem(Uso::Gravacao) && !na_imagem(Uso::Clipe) && !na_imagem(Uso::Live));
        definir(Uso::Live, false, Some((0.5, 0.5, 0.2)));
        assert_eq!((lugar(Uso::Gravacao), lugar(Uso::Live), lugar(Uso::Clipe)), (Some((0.1, 0.2, 0.3)), Some((0.5, 0.5, 0.2)), None));
    }

    #[test]
    fn tira_o_tremor_da_chegada() {
        let mut r = Relogio::default();
        let quadro = SECOND / 30;
        let v: Vec<i64> = (0..60).map(|i| r.acertar(i * quadro, 5 * SECOND + i * quadro + [0, 90_000, 30_000][i as usize % 3])).collect();
        assert!(v.windows(2).all(|x| x[1] - x[0] == quadro));
        // A câmera recomeçou do zero: segue em frente, sem voltar no tempo.
        assert!(r.acertar(0, 9 * SECOND) == 9 * SECOND);
    }
}
