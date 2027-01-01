//! A chave de transmissão de cada plataforma, guardada com a proteção do Windows (DPAPI): só abre nesta conta, neste PC.
//! Ela nunca volta para a tela nem entra em registro.

use crate::live::Plataforma;
use std::path::PathBuf;
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData};
use windows::core::PCWSTR;

fn arquivo(p: Plataforma) -> PathBuf {
    crate::ajustes::pasta().join(match p {
        Plataforma::Twitch => "transmissao.chave".to_string(),
        _ => format!("transmissao-{}.chave", p.id()),
    })
}

/// Só a chave, mesmo que venha com espaços ou com opções depois dela. A de uma plataforma não entra na outra.
fn limpar(p: Plataforma, t: &str) -> Option<&str> {
    let c = t.trim().split('?').next().unwrap_or("");
    let (da_twitch, do_kick) = (c.starts_with("live_"), c.starts_with("sk_"));
    let dela = match p {
        Plataforma::Twitch => da_twitch,
        Plataforma::Kick => !da_twitch,
        Plataforma::YouTube => !da_twitch && !do_kick && c.contains('-'),
    };
    (dela && (16..=128).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')).then_some(c)
}

/// O endereço que o Kick mostra. Só vale dentro do serviço que ele usa: a chave não vai para um servidor qualquer.
fn limpar_servidor(t: &str) -> Option<&str> {
    let s = t.trim().strip_prefix("rtmps://")?.trim_end_matches('/');
    let s = s.strip_suffix("/app").unwrap_or(s);
    let s = s.strip_suffix(":443").unwrap_or(s);
    (s.len() < 120 && s.ends_with(".live-video.net") && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')).then_some(s)
}

pub fn passar(b: &[u8], fechar: bool) -> Option<Vec<u8>> {
    let e = CRYPT_INTEGER_BLOB { cbData: b.len() as u32, pbData: b.as_ptr() as _ };
    let mut s = CRYPT_INTEGER_BLOB::default();
    unsafe {
        if fechar {
            CryptProtectData(&e, PCWSTR::null(), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut s).ok()?;
        } else {
            CryptUnprotectData(&e, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut s).ok()?;
        }
        let r = std::slice::from_raw_parts(s.pbData, s.cbData as usize).to_vec();
        LocalFree(Some(HLOCAL(s.pbData as _)));
        Some(r)
    }
}

/// `servidor` só conta no Kick; vazio, vale o de sempre.
pub fn guardar(p: Plataforma, t: &str, servidor: &str) -> Result<(), &'static str> {
    let mut c = limpar(p, t).ok_or("formato")?.to_string();
    if p == Plataforma::Kick && !servidor.trim().is_empty() {
        c = format!("{c}\n{}", limpar_servidor(servidor).ok_or("servidor")?);
    }
    let b = passar(c.as_bytes(), true).ok_or("windows")?;
    std::fs::write(arquivo(p), b).map_err(|_| "disco")
}

pub fn ler(p: Plataforma) -> Option<String> {
    String::from_utf8(passar(&std::fs::read(arquivo(p)).ok()?, false)?).ok()
}

pub fn existe(p: Plataforma) -> bool {
    arquivo(p).exists()
}

pub fn apagar(p: Plataforma) {
    let _ = std::fs::remove_file(arquivo(p));
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn protege_e_confere_o_formato() {
        let c = "live_123456789_AbCdEfGhIjKlMnOp";
        use Plataforma::*;
        assert_eq!(limpar(Twitch, &format!("  {c}?bandwidthtest=true\n")), Some(c));
        let (k, y) = ("sk_us-west-2_AbCdEfGhIjKl_MnOpQrStUv", "abcd-1234-efgh-5678-ijkl");
        assert_eq!((limpar(Kick, k), limpar(YouTube, y)), (Some(k), Some(y)));
        for (p, trocada) in [(Twitch, k), (Twitch, y), (Kick, c), (YouTube, c), (YouTube, k), (YouTube, "https://studio.youtube.com/a-b")] {
            assert!(limpar(p, trocada).is_none(), "{p:?} {trocada}");
        }
        for bom in ["rtmps://a1.global-contribute.live-video.net:443/app", " rtmps://a1.global-contribute.live-video.net/app/ ", "rtmps://a1.global-contribute.live-video.net"] {
            assert_eq!(limpar_servidor(bom), Some("a1.global-contribute.live-video.net"), "{bom}");
        }
        for ruim in ["", "rtmp://a1.live-video.net/app", "rtmps://fora.com/app", "rtmps://fora.com/x.live-video.net", "rtmps://a@b.live-video.net", "rtmps://falso-live-video.net"] {
            assert!(limpar_servidor(ruim).is_none(), "{ruim}");
        }
        for ruim in ["", "live_1", "senha qualquer com espaço", "https://dashboard.twitch.tv/live_123456789_abc"] {
            assert!(limpar(Twitch, ruim).is_none(), "{ruim}");
        }
        let f = passar(c.as_bytes(), true).unwrap();
        assert!(!f.windows(8).any(|j| j == &c.as_bytes()[..8]));
        assert_eq!(passar(&f, false).unwrap(), c.as_bytes());
        assert!(passar(b"lixo", false).is_none());
    }
}
