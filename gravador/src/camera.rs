//! A webcam, para quem liga essa opção. De fábrica, entra na própria imagem gravada, no lugar escolhido nos
//! ajustes. No modo separado, vira uma segunda faixa de vídeo do clipe, e o lugar é escolhido no editor. Sem a opção ligada, nada daqui roda: nem a câmera acende, nem um
//! segundo codificador é aberto. Usa o próprio Windows (Media Foundation), então serve para qualquer
//! câmera que ele reconheça, inclusive o celular.

use crate::capture;
use crate::clock::{self, SECOND};
use crate::encoder::{EncoderSettings, H264Encoder, pack};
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

/// Quantas gravações estão usando a câmera. A prévia sai da frente quando há alguma.
static GRAVANDO: AtomicUsize = AtomicUsize::new(0);
static OCUPADA: AtomicBool = AtomicBool::new(false);

/// A vez de usar a câmera: muitas não aceitam ser abertas duas vezes.
struct Vez;

impl Vez {
    fn esperar(desistir: &dyn Fn() -> bool) -> Result<Self> {
        for _ in 0..400 {
            if desistir() {
                break;
            }
            if !OCUPADA.swap(true, Ordering::AcqRel) {
                return Ok(Self);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Err(error("a câmera está ocupada"))
    }
}

impl Drop for Vez {
    fn drop(&mut self) {
        OCUPADA.store(false, Ordering::Release);
    }
}

/// A câmera aberta. Ao sair de uso, apaga a luz dela.
struct Fonte {
    leitor: IMFSourceReader,
    origem: Option<IMFMediaSource>,
    /// Só no teste: quando o vídeo começou e quanto já repetiu.
    inicio: i64,
    volta: i64,
    /// Por último: a vez só passa adiante com a câmera já fechada.
    _vez: Vez,
}

impl Drop for Fonte {
    fn drop(&mut self) {
        if let Some(o) = &self.origem {
            let _ = unsafe { o.Shutdown() };
        }
        PREVIA.lock().quadro = None;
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

/// O quadro mais novo da webcam, que a captura cola por cima do jogo.
#[derive(Default)]
pub struct Ultima(pub Mutex<Quadro>);

/// Imagem em NV12. Número zero: não há imagem.
#[derive(Default)]
pub struct Quadro {
    pub numero: u32,
    pub largura: u32,
    pub altura: u32,
    pub bytes: Vec<u8>,
}

/// Canto de cima à esquerda e largura, de 0 a 1. Vale na hora, sem recomeçar a gravação.
/// Vazio: embaixo, à direita.
pub type Lugar = Option<(f64, f64, f64)>;
pub static LUGAR: Mutex<Lugar> = Mutex::new(None);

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

/// Para onde vai a imagem da câmera.
pub enum Destino {
    Imagem(Arc<Ultima>),
    Faixa(Arc<Mutex<Ring>>),
}

/// A imagem ao vivo que aparece nos ajustes, para escolher o lugar da webcam antes de gravar.
struct Previa {
    id: String,
    /// Último pedido da tela. Sem pedido por 2 segundos, a câmera fecha.
    pedido: i64,
    quer: bool,
    aberta: bool,
    numero: u32,
    /// Largura e altura (u16), número (u32) e a imagem em RGBA.
    quadro: Option<Arc<Vec<u8>>>,
    erro: &'static str,
    de_novo: i64,
}

static PREVIA: Mutex<Previa> = Mutex::new(Previa {
    id: String::new(), pedido: 0, quer: false, aberta: false, numero: 0, quadro: None, erro: "", de_novo: 0,
});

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
        let mut p = PREVIA.lock();
        if !std::mem::take(&mut p.quer) {
            return;
        }
        p.numero += 1;
        p.numero
    };
    let q = Arc::new(reduzir(nv12, larg as usize, alt as usize, numero));
    let mut p = PREVIA.lock();
    p.quadro = Some(q);
    p.erro = "";
}

/// A imagem mais nova depois da número `visto`. Vem da gravação, se ela estiver usando a câmera; senão,
/// a câmera é aberta só para isto. No erro, o texto para a tela (vazio: ainda abrindo).
pub fn previa(id: &str, visto: u32) -> std::result::Result<Arc<Vec<u8>>, &'static str> {
    {
        let mut p = PREVIA.lock();
        let agora = clock::now();
        (p.pedido, p.quer) = (agora, true);
        if p.id != id {
            (p.id, p.erro, p.de_novo) = (id.into(), "", 0);
        }
        if GRAVANDO.load(Ordering::Relaxed) == 0 && !p.aberta && agora >= p.de_novo {
            p.aberta = true;
            std::thread::spawn(ao_vivo);
        }
    }
    for _ in 0..80 {
        {
            let p = PREVIA.lock();
            match &p.quadro {
                Some(q) if p.numero > visto && q[4..8] != visto.to_le_bytes() => return Ok(q.clone()),
                _ if !p.erro.is_empty() => return Err(p.erro),
                _ => {}
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(8));
    }
    Err("")
}

fn ao_vivo() {
    crate::preparar();
    let id = PREVIA.lock().id.clone();
    let sair = || {
        let p = PREVIA.lock();
        GRAVANDO.load(Ordering::Relaxed) > 0 || p.id != id || clock::now() - p.pedido > 2 * SECOND
    };
    let r = (|| {
        let mut fonte = abrir(&id, &sair)?;
        let (larg, alt, _) = preparar(&fonte.leitor)?;
        while !sair() {
            if let Some((_, a)) = fonte.ler()? {
                com_bytes(&a, (larg * alt * 3 / 2) as usize, |b| mostrar(b, larg, alt))?;
            }
        }
        Ok(())
    })();
    let desistiu = sair();
    let mut p = PREVIA.lock();
    p.aberta = false;
    if let (Err(e), false) = (r, desistiu) {
        log!("camera (previa): {e}");
        (p.erro, p.de_novo) = (motivo(&e), clock::now() + 2 * SECOND);
    }
    drop(p);
    crate::devolver_memoria();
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

fn abrir(id: &str, desistir: &dyn Fn() -> bool) -> Result<Fonte> {
    let _vez = Vez::esperar(desistir)?;
    unsafe {
        let mut a = None;
        MFCreateAttributes(&mut a, 1)?;
        let a = a.unwrap();
        // Converte o formato da câmera (MJPG, YUY2...) para o que o codificador aceita.
        a.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        if let Some(p) = de_mentira() {
            let p = windows::core::HSTRING::from(p.as_os_str());
            return Ok(Fonte { leitor: MFCreateSourceReaderFromURL(&p, &a)?, origem: None, inicio: clock::now(), volta: 0, _vez });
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
            Ok(leitor) => Ok(Fonte { leitor, origem: Some(origem), inicio: 0, volta: 0, _vez }),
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

/// Linha da câmera. Se ela for desligada no meio do jogo, espera voltar sem parar a gravação.
pub fn run(id: String, destino: Destino, parar: Arc<AtomicBool>, estado: Arc<Mutex<String>>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    GRAVANDO.fetch_add(1, Ordering::Relaxed);
    let mut falhas = 0;
    while !parar.load(Ordering::Relaxed) {
        let r = match &destino {
            Destino::Imagem(u) => {
                let r = na_imagem(&id, u, &parar, &estado);
                *u.0.lock() = Quadro::default();
                r
            }
            Destino::Faixa(anel) => sessao(&id, anel, &parar, &estado),
        };
        if let Err(e) = r {
            falhas += 1;
            if falhas == 1 {
                log!("camera: {e}");
            }
            let m = motivo(&e);
            *estado.lock() = m.into();
            PREVIA.lock().erro = m;
            for _ in 0..30 {
                if parar.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
    GRAVANDO.fetch_sub(1, Ordering::Relaxed);
}

fn na_imagem(id: &str, ultima: &Ultima, parar: &AtomicBool, estado: &Mutex<String>) -> Result<()> {
    let mut fonte = abrir(id, &|| parar.load(Ordering::Relaxed))?;
    let (larg, alt, fps) = preparar(&fonte.leitor)?;
    log!("camera: {larg}x{alt} a {fps} fps, dentro da imagem");
    while !parar.load(Ordering::Relaxed) {
        let Some((_, amostra)) = fonte.ler()? else { continue };
        com_bytes(&amostra, (larg * alt * 3 / 2) as usize, |b| {
            {
                let mut q = ultima.0.lock();
                q.bytes.clear();
                q.bytes.extend_from_slice(b);
                (q.largura, q.altura, q.numero) = (larg, alt, q.numero.wrapping_add(1).max(1));
            }
            mostrar(b, larg, alt);
        })?;
        let mut e = estado.lock();
        if *e != "ok" {
            *e = "ok".into();
        }
    }
    Ok(())
}

fn sessao(id: &str, anel: &Mutex<Ring>, parar: &AtomicBool, estado: &Mutex<String>) -> Result<()> {
    let mut fonte = abrir(id, &|| parar.load(Ordering::Relaxed))?;
    let (larg, alt, fps) = preparar(&fonte.leitor)?;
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
    log!("camera: {larg}x{alt} a {fps} fps, {} kbps", bitrate / 1000);

    let mut ao_sair = |p| anel.lock().push_camera(p);
    let mut ao_mudar = |s| anel.lock().update_camera_header(s);
    let (mut relogio, mut vez) = (Relogio::default(), 0);
    let tamanho = (larg * alt * 3 / 2) as usize;
    while !parar.load(Ordering::Relaxed) {
        let Some((hora, amostra)) = fonte.ler()? else { continue };
        let pts = relogio.acertar(hora, clock::now());
        // Com a placa ocupada, espera um pouco; se não der, este quadro fica de fora.
        for _ in 0..10 {
            codificador.poll(&mut ao_sair, &mut ao_mudar)?;
            if codificador.wants_input() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        if !codificador.wants_input() {
            continue;
        }
        com_bytes(&amostra, tamanho, |b| {
            unsafe { context.UpdateSubresource(&texturas[vez], 0, None, b.as_ptr() as _, larg, 0) };
            mostrar(b, larg, alt);
        })?;
        codificador.submit(&texturas[vez], pts, SECOND / fps as i64)?;
        vez = (vez + 1) % TEXTURAS;
        codificador.poll(&mut ao_sair, &mut ao_mudar)?;
        let mut e = estado.lock();
        if *e != "ok" {
            *e = "ok".into();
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
    fn uma_camera_por_vez() {
        let v = Vez::esperar(&|| false).unwrap();
        assert!(Vez::esperar(&|| true).is_err());
        let t = std::thread::spawn(|| Vez::esperar(&|| false).is_ok());
        std::thread::sleep(std::time::Duration::from_millis(30));
        drop(v);
        assert!(t.join().unwrap());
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
