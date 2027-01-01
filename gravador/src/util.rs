//! Consultas ao Windows: processos, janela da frente, hora, aviso sonoro e registro.

use std::sync::OnceLock;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::*;
use windows::core::{PCWSTR, PWSTR, w};

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Compara com a lista. `redm*` vale para qualquer programa que comece com "redm".
pub fn combina(lista: &[String], exe: &str) -> bool {
    let exe = exe.to_lowercase();
    lista.iter().any(|p| match p.strip_suffix('*') {
        Some(inicio) => !inicio.is_empty() && exe.starts_with(inicio),
        None => *p == exe,
    })
}

pub struct Process {
    pub pid: u32,
    pub parent: u32,
    pub exe: String,
}

/// O som de um processo já traz o dos filhos: só o mais antigo da família é gravado.
pub fn tem_ancestral(todos: &[Process], p: &Process, lista: &[String]) -> bool {
    let mut pid = p.parent;
    for _ in 0..16 {
        let Some(q) = todos.iter().find(|q| q.pid == pid && q.pid != p.pid) else { return false };
        if combina(lista, &q.exe) {
            return true;
        }
        pid = q.parent;
    }
    false
}

pub fn processes() -> Vec<Process> {
    let mut out = Vec::new();
    unsafe {
        let Ok(foto) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(foto, &mut e).is_ok();
        while ok {
            let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            out.push(Process {
                pid: e.th32ProcessID,
                parent: e.th32ParentProcessID,
                exe: String::from_utf16_lossy(&e.szExeFile[..n]),
            });
            ok = Process32NextW(foto, &mut e).is_ok();
        }
        let _ = CloseHandle(foto);
    }
    out
}

pub fn process_path(pid: u32) -> Option<String> {
    unsafe {
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut b = [0u16; 1024];
        let mut n = b.len() as u32;
        let r = QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, PWSTR(b.as_mut_ptr()), &mut n);
        let _ = CloseHandle(p);
        r.ok()?;
        Some(String::from_utf16_lossy(&b[..n as usize]))
    }
}

pub fn windows_build() -> u32 {
    let mut b = [0u16; 16];
    let mut n = size_of_val(&b) as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
            w!("CurrentBuildNumber"),
            RRF_RT_REG_SZ,
            None,
            Some(b.as_mut_ptr() as _),
            Some(&mut n),
        )
    };
    if r.is_err() {
        return 0;
    }
    String::from_utf16_lossy(&b).trim_end_matches('\0').parse().unwrap_or(0)
}

/// O Windows guarda, para o Modo de Jogo, o caminho de cada jogo que ele já reconheceu neste PC.
pub fn windows_diz_que_e_jogo(caminho: &str) -> bool {
    unsafe {
        let mut chave = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, w!(r"System\GameConfigStore\Children"), None, KEY_READ, &mut chave).is_err() {
            return false;
        }
        let mut achou = false;
        for i in 0.. {
            let mut nome = [0u16; 128];
            let mut n = nome.len() as u32;
            if RegEnumKeyExW(chave, i, Some(PWSTR(nome.as_mut_ptr())), &mut n, None, None, None, None).is_err() {
                break;
            }
            let mut v = [0u16; 1024];
            let mut t = size_of_val(&v) as u32;
            let r = RegGetValueW(
                chave,
                PCWSTR(nome.as_ptr()),
                w!("MatchedExeFullPath"),
                RRF_RT_REG_SZ,
                None,
                Some(v.as_mut_ptr() as _),
                Some(&mut t),
            );
            if r.is_ok() && String::from_utf16_lossy(&v).trim_end_matches('\0').eq_ignore_ascii_case(caminho) {
                achou = true;
                break;
            }
        }
        let _ = RegCloseKey(chave);
        achou
    }
}

/// Liga ou desliga a abertura junto com o Windows, só para este usuário.
pub fn abrir_com_windows(sim: bool) {
    // A versão de teste não mexe no início automático do programa instalado.
    if cfg!(debug_assertions) {
        return;
    }
    let chave = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let nome = w!("AfterClutch");
    unsafe {
        // Nomes que o programa já teve.
        for velho in [w!("CortaClipe"), w!("CortaClipeGravador")] {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, chave, velho);
        }
        if sim {
            let exe = std::env::current_exe().unwrap_or_default();
            let v = wide(&format!("\"{}\" --escondido", exe.display()));
            let _ = RegSetKeyValueW(HKEY_CURRENT_USER, chave, nome, REG_SZ.0, Some(v.as_ptr() as _), (v.len() * 2) as u32);
        } else {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, chave, nome);
        }
    }
}

/// Relógio de 1 ms enquanto existir. O codificador da AMD dorme um instante por quadro; no relógio
/// comum do Windows (15,6 ms) essa pausa dobra de tamanho e o vídeo perde quadros.
pub struct RelogioFino;

impl RelogioFino {
    pub fn pedir() -> Self {
        use windows::Win32::System::Threading::*;
        // Sem janela aberta, o Windows 11 ignoraria o pedido e pouparia energia neste programa.
        let estado = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        unsafe {
            let _ = SetProcessInformation(
                GetCurrentProcess(), ProcessPowerThrottling, &estado as *const _ as _, size_of_val(&estado) as u32,
            );
            windows::Win32::Media::timeBeginPeriod(1);
        }
        Self
    }
}

impl Drop for RelogioFino {
    fn drop(&mut self) {
        unsafe { windows::Win32::Media::timeEndPeriod(1) };
    }
}

/// Tira da memória o que não está em uso. O que for preciso volta sozinho.
pub fn devolver_memoria() {
    use windows::Win32::System::{ProcessStatus::EmptyWorkingSet, Threading::GetCurrentProcess};
    let _ = unsafe { EmptyWorkingSet(GetCurrentProcess()) };
}

/// O mesmo para o navegador embutido: estes processos e os que eles abriram. A memória volta sozinha no próximo uso.
pub fn aparar(raizes: &[u32]) {
    use windows::Win32::System::Threading::{PROCESS_SET_QUOTA, SetProcessWorkingSetSize};
    let todos = processes();
    let mut ids: Vec<u32> = raizes.iter().copied().filter(|p| *p != 0).collect();
    let mut i = 0;
    while i < ids.len() {
        let pai = ids[i];
        let filhos: Vec<u32> = todos.iter().filter(|p| p.parent == pai && p.exe.eq_ignore_ascii_case(NAVEGADOR) && !ids.contains(&p.pid)).map(|p| p.pid).collect();
        ids.extend(filhos);
        i += 1;
    }
    for id in ids {
        unsafe {
            if let Ok(p) = OpenProcess(PROCESS_SET_QUOTA | PROCESS_QUERY_LIMITED_INFORMATION, false, id) {
                let _ = SetProcessWorkingSetSize(p, usize::MAX, usize::MAX);
                let _ = CloseHandle(p);
            }
        }
    }
}

const NAVEGADOR: &str = "msedgewebview2.exe";

/// O navegador da janela do programa: o que este processo abriu, menos o dos alertas, que se cuida sozinho.
/// Devolve se vale repetir daqui a pouco: a janela está aberta, mas quem está na frente é outro programa.
pub fn aparar_janela() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let (eu, alertas) = (std::process::id(), crate::fontes::processo());
    let r: Vec<u32> = processes().iter().filter(|p| p.parent == eu && p.exe.eq_ignore_ascii_case(NAVEGADOR) && Some(p.pid) != alertas).map(|p| p.pid).collect();
    aparar(&r);
    let mut na_frente = 0;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut na_frente)) };
    !r.is_empty() && na_frente != eu
}

/// "2026-12-31 02-30-15"
pub fn agora() -> String {
    let t = unsafe { GetLocalTime() };
    format!("{:04}-{:02}-{:02} {:02}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

/// Uma nota de sino macio: começa em `em` segundos e some sozinha em cerca de `dura`.
struct Nota {
    em: f32,
    freq: f32,
    forca: f32,
    dura: f32,
    /// -1 esquerda, 1 direita.
    lado: f32,
}

/// WAV estéreo com um estalo curto, opcional, seguido das notas.
fn sino(estalo: bool, notas: &[Nota], total: f32) -> Vec<u8> {
    const TAXA: u32 = 44_100;
    // Parciais de lâmina de madeira e metal: as agudas somem antes.
    const PARCIAIS: [(f32, f32, f32); 4] = [(1.0, 1.0, 1.0), (2.0, 0.22, 0.6), (3.93, 0.16, 0.22), (9.2, 0.05, 0.07)];
    let tau = std::f32::consts::TAU;
    let (mut ruido, mut filtro) = (0x2f6e2b1u32, 0.0f32);
    let n = (total * TAXA as f32) as u32;
    let mut pcm: Vec<u8> = Vec::with_capacity(n as usize * 4);
    for i in 0..n {
        let t = i as f32 / TAXA as f32;
        let (mut e, mut d) = (0.0, 0.0);
        if estalo {
            ruido = ruido.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let bruto = (ruido >> 16) as f32 / 32768.0 - 1.0;
            filtro += (bruto - filtro) * 0.45;
            // Dois toques colados, como uma tesoura fechando.
            let toque = |t0: f32| if t < t0 { 0.0 } else { ((t - t0) / 0.0008).min(1.0) * (-(t - t0) / 0.0045).exp() };
            let v = (bruto - filtro) * (toque(0.0) * 0.16 + toque(0.026) * 0.24);
            e += v;
            d += v;
        }
        for q in notas.iter().filter(|q| t >= q.em) {
            let t = t - q.em;
            let ataque = (t / 0.003).min(1.0);
            let v: f32 = PARCIAIS
                .iter()
                .filter(|p| q.freq * p.0 < 16_000.0)
                .map(|&(m, f, some)| (t * q.freq * m * tau).sin() * f * (-t * 5.0 / (q.dura * some)).exp())
                .sum::<f32>() * ataque * q.forca;
            e += v * (1.0 - q.lado.max(0.0));
            d += v * (1.0 + q.lado.min(0.0));
        }
        let fim = ((total - t) / 0.03).min(1.0);
        for v in [e, d] {
            pcm.extend_from_slice(&(((v * fim).tanh() * i16::MAX as f32) as i16).to_le_bytes());
        }
    }
    let n = pcm.len() as u32;
    let mut w = Vec::with_capacity(44 + pcm.len());
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + n).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    for x in [16u32, 1 | 2 << 16, TAXA, TAXA * 4, 4 | 16 << 16] {
        w.extend_from_slice(&x.to_le_bytes());
    }
    w.extend_from_slice(b"data");
    w.extend_from_slice(&n.to_le_bytes());
    w.extend(pcm);
    w
}

fn som_certo() -> Vec<u8> {
    let nota = |em, freq, forca, dura, lado| Nota { em, freq, forca, dura, lado };
    sino(true, &[nota(0.045, 783.99, 0.26, 0.42, -0.25), nota(0.135, 1174.66, 0.30, 0.75, 0.25)], 0.85)
}

fn som_erro() -> Vec<u8> {
    let nota = |em, freq, dura| Nota { em, freq, forca: 0.34, dura, lado: 0.0 };
    sino(false, &[nota(0.0, 329.63, 0.3), nota(0.13, 246.94, 0.5)], 0.6)
}

/// Tesoura e duas notas subindo: clipe salvo. Duas notas graves descendo: não salvou.
pub fn tocar_aviso(ok: bool) {
    // Os roteiros de teste rodam calados.
    if cfg!(debug_assertions) && std::env::var_os("CORTA_FORA").is_some() {
        return;
    }
    static CERTO: OnceLock<Vec<u8>> = OnceLock::new();
    static ERRO: OnceLock<Vec<u8>> = OnceLock::new();
    let som = if ok { CERTO.get_or_init(som_certo) } else { ERRO.get_or_init(som_erro) };
    unsafe {
        let _ = PlaySoundW(PCWSTR(som.as_ptr() as *const u16), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT);
    }
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn sons_sem_estourar() {
        for (nome, som) in [("salvo", som_certo()), ("erro", som_erro())] {
            let pico = som[44..].chunks(2).map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs()).max().unwrap();
            assert!((8_000..24_000).contains(&pico), "{nome}: {pico}");
            if let Some(p) = std::env::var_os("CORTA_DESENHO") {
                std::fs::write(std::path::Path::new(&p).join(format!("{nome}.wav")), som).unwrap();
            }
        }
    }

    #[test]
    fn reconhece_programas_e_familias() {
        let l = vec!["redm*".to_string(), "discord.exe".to_string()];
        assert!(combina(&l, "RedM_b1491_GTAProcess.exe") && combina(&l, "Discord.exe"));
        assert!(!combina(&l, "DiscordPTB.exe") && !combina(&["*".to_string()], "x.exe"));
        let p = |pid, parent, exe: &str| Process { pid, parent, exe: exe.into() };
        let t = [p(10, 1, "RedM.exe"), p(11, 10, "ajuda.exe"), p(12, 11, "RedM_GTAProcess.exe"), p(20, 1, "discord.exe")];
        let raizes: Vec<u32> = t.iter().filter(|x| combina(&l, &x.exe) && !tem_ancestral(&t, x, &l)).map(|x| x.pid).collect();
        assert_eq!(raizes, [10, 20]);
    }
}