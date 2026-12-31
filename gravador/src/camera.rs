//! A webcam, para quem liga essa opção: vira uma segunda faixa de vídeo dentro do clipe, e a posição é
//! escolhida depois, no editor. Sem a opção ligada, nada daqui roda: nem a câmera acende, nem um
//! segundo codificador é aberto. Usa o próprio Windows (Media Foundation), então serve para qualquer
//! câmera que ele reconheça, inclusive o celular.

use crate::capture;
use crate::clock::{self, SECOND};
use crate::encoder::{EncoderSettings, H264Encoder, pack};
use crate::ring::{Ring, VideoFormat};
use crate::rt::{Mutex, Result, error};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
}

impl Drop for Fonte {
    fn drop(&mut self) {
        if let Some(o) = &self.origem {
            let _ = unsafe { o.Shutdown() };
        }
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
            return Ok(Fonte { leitor: MFCreateSourceReaderFromURL(&p, &a)?, origem: None });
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
            Ok(leitor) => Ok(Fonte { leitor, origem: Some(origem) }),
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
pub fn run(id: String, anel: Arc<Mutex<Ring>>, parar: Arc<AtomicBool>, estado: Arc<Mutex<String>>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut falhas = 0;
    while !parar.load(Ordering::Relaxed) {
        if let Err(e) = sessao(&id, &anel, &parar, &estado) {
            falhas += 1;
            if falhas == 1 {
                log!("camera: {e}");
            }
            *estado.lock() = if e.code() == E_ACCESSDENIED {
                "O Windows está bloqueando a câmera. Libere em Configurações do Windows > Privacidade > Câmera.".into()
            } else {
                "A câmera não abriu. Veja se ela está ligada e se outro programa não está usando.".into()
            };
            for _ in 0..30 {
                if parar.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
}

fn sessao(id: &str, anel: &Mutex<Ring>, parar: &AtomicBool, estado: &Mutex<String>) -> Result<()> {
    let fonte = abrir(id)?;
    let (larg, alt, fps) = preparar(&fonte.leitor)?;
    let (device, context, luid) = capture::dispositivo()?;
    // Perto de 4 Mbps em 720p a 30 quadros.
    let bitrate = ((larg * alt) as f64 * fps.min(30) as f64 * 0.145).clamp(1_500_000.0, 5_000_000.0) as u32;
    // Um quadro inteiro a cada meio segundo: é o máximo que a câmera pode faltar no começo do clipe.
    let ajuste = EncoderSettings { width: larg, height: alt, fps, bitrate, gop: (fps / 2).max(1) };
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
    let (mut relogio, mut vez, mut volta) = (Relogio::default(), 0, 0);
    let (inicio, tamanho) = (clock::now(), (larg * alt * 3 / 2) as usize);
    while !parar.load(Ordering::Relaxed) {
        let (mut marcas, mut hora, mut amostra) = (0, 0, None);
        unsafe { fonte.leitor.ReadSample(VIDEO, 0, None, Some(&mut marcas), Some(&mut hora), Some(&mut amostra))? };
        if marcas & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
            return Err(error("a câmera parou de responder"));
        }
        if marcas & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            if de_mentira().is_none() {
                return Err(error("a câmera foi desligada"));
            }
            volta = clock::now() - inicio;
            unsafe { fonte.leitor.SetCurrentPosition(&GUID::zeroed(), &0i64.into())? };
            continue;
        }
        let Some(amostra) = amostra else { continue };
        if de_mentira().is_some() {
            // Um arquivo entrega tudo de uma vez: segura até a hora de cada quadro.
            hora += volta;
            std::thread::sleep(std::time::Duration::from_nanos((inicio + hora - clock::now()).max(0) as u64 * 100));
        }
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
        unsafe {
            let b = amostra.ConvertToContiguousBuffer()?;
            let (mut p, mut n) = (std::ptr::null_mut(), 0);
            b.Lock(&mut p, None, Some(&mut n))?;
            let inteiro = n as usize >= tamanho;
            if inteiro {
                context.UpdateSubresource(&texturas[vez], 0, None, p as _, larg, 0);
            }
            b.Unlock()?;
            if !inteiro {
                return Err(error("a câmera mandou uma imagem incompleta"));
            }
        }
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
    fn tira_o_tremor_da_chegada() {
        let mut r = Relogio::default();
        let quadro = SECOND / 30;
        let v: Vec<i64> = (0..60).map(|i| r.acertar(i * quadro, 5 * SECOND + i * quadro + [0, 90_000, 30_000][i as usize % 3])).collect();
        assert!(v.windows(2).all(|x| x[1] - x[0] == quadro));
        // A câmera recomeçou do zero: segue em frente, sem voltar no tempo.
        assert!(r.acertar(0, 9 * SECOND) == 9 * SECOND);
    }
}
