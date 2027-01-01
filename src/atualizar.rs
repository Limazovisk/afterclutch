//! Versão nova: pergunta à página pública do projeto no GitHub, baixa o instalador de lá e confere o
//! arquivo antes de abrir. Fora a live e os alertas dela, é a única parte do programa que usa a internet. Só roda com a janela aberta,
//! e o aviso pode ser desligado em Configurações. Quem baixa é o `curl.exe` do próprio Windows.

use serde_json::Value;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const VERSAO: &str = "https://api.github.com/repos/Limazovisk/afterclutch/releases/latest";
const ARQUIVOS: &str = "https://github.com/Limazovisk/afterclutch/releases/download/";
const NOME: &str = "AfterClutch-Instalador.exe";
pub const ATUAL: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, PartialEq)]
pub struct Nova {
    pub versao: String,
    pub bytes: u64,
    endereco: String,
    sha256: String,
}

pub fn numeros(v: &str) -> Option<[u32; 3]> {
    let mut n = v.trim_start_matches('v').split('.').map(|x| x.parse().ok());
    let r = [n.next()??, n.next()??, n.next()??];
    n.next().is_none().then_some(r)
}

/// O instalador da versão publicada, se ela for mais nova que a `atual`. Sem a impressão digital do
/// arquivo ou com endereço fora do projeto, é como se não houvesse.
fn ler(v: &Value, atual: &str, de_onde: &str) -> Option<Nova> {
    let versao = numeros(v["tag_name"].as_str()?)?;
    if versao <= numeros(atual)? {
        return None;
    }
    let a = v["assets"].as_array()?.iter().find(|a| a["name"] == NOME)?;
    let endereco = a["browser_download_url"].as_str().filter(|e| e.starts_with(de_onde))?;
    let sha256 = a["digest"].as_str()?.strip_prefix("sha256:").filter(|d| d.len() == 64)?;
    Some(Nova {
        versao: versao.map(|n| n.to_string()).join("."),
        bytes: a["size"].as_u64()?,
        endereco: endereco.into(),
        sha256: sha256.to_lowercase(),
    })
}

/// Só no teste: um arquivo faz o papel da resposta do GitHub.
fn de_mentira() -> Option<String> {
    std::env::var("CORTA_VERSAO").ok().filter(|_| cfg!(debug_assertions))
}

fn curl(endereco: &str) -> Command {
    let sistema = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let mut c = Command::new(PathBuf::from(sistema).join(r"System32\curl.exe"));
    // -q: não lê configuração de fora. Só HTTPS, também nos redirecionamentos.
    c.arg("-q").args(["-sSfL", "--connect-timeout", "15", "-A", "AfterClutch"]).creation_flags(0x0800_0000);
    if de_mentira().is_none() {
        c.args(["--proto", "=https"]);
    }
    c.arg(endereco);
    c
}

pub fn procurar() -> Result<Option<Nova>, String> {
    let falso = de_mentira();
    let s = curl(falso.as_deref().unwrap_or(VERSAO)).args(["--max-time", "20"]).output().map_err(|e| e.to_string())?;
    if !s.status.success() {
        return Err(String::from_utf8_lossy(&s.stderr).trim().into());
    }
    let v = serde_json::from_slice(&s.stdout).map_err(|e| e.to_string())?;
    Ok(ler(&v, ATUAL, if falso.is_some() { "file:///" } else { ARQUIVOS }))
}

#[link(name = "bcrypt")]
extern "system" {
    fn BCryptHash(algoritmo: usize, chave: *const u8, nc: u32, dados: *const u8, nd: u32, saida: *mut u8, ns: u32) -> i32;
}

fn sha256(b: &[u8]) -> Option<String> {
    const SHA256: usize = 0x41;
    let mut r = [0u8; 32];
    let ok = unsafe { BCryptHash(SHA256, std::ptr::null(), 0, b.as_ptr(), b.len() as u32, r.as_mut_ptr(), 32) } == 0;
    ok.then(|| r.iter().map(|x| format!("{x:02x}")).collect())
}

/// Baixa e confere. `avisar` recebe quanto já veio, de 0 a 100.
pub fn baixar(n: &Nova, pasta: &Path, avisar: impl Fn(u64)) -> Result<PathBuf, String> {
    let _ = fs::remove_dir_all(pasta);
    fs::create_dir_all(pasta).map_err(|e| e.to_string())?;
    let destino = pasta.join(NOME);
    let mut c = curl(&n.endereco)
        // Desiste se ficar um minuto quase parado.
        .args(["--speed-limit", "1000", "--speed-time", "60", "-o"])
        .arg(&destino)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let fim = loop {
        if let Some(f) = c.try_wait().map_err(|e| e.to_string())? {
            break f;
        }
        avisar(fs::metadata(&destino).map_or(0, |m| m.len()) * 100 / n.bytes.max(1));
        std::thread::sleep(Duration::from_millis(300));
    };
    let certo = fim.success() && fs::read(&destino).ok().and_then(|b| sha256(&b)).as_deref() == Some(&n.sha256);
    if !certo {
        let _ = fs::remove_dir_all(pasta);
        return Err(if fim.success() { "o arquivo baixado não confere" } else { "o download parou" }.into());
    }
    Ok(destino)
}

/// Abre o instalador, que espera este programa fechar, troca os arquivos e abre a versão nova.
pub fn instalar(instalador: &Path) -> std::io::Result<()> {
    Command::new(instalador).args(["/SILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/atualizar=1"]).spawn().map(|_| ())
}

#[cfg(test)]
mod testes {
    use super::*;
    use serde_json::json;

    fn pagina(tag: &str, endereco: &str, digital: &str) -> Value {
        json!({"tag_name": tag, "assets": [{"name": "outro.zip"}, {"name": NOME, "size": 5, "browser_download_url": endereco, "digest": digital}]})
    }

    #[test]
    fn so_oferece_o_que_e_mais_novo_e_do_projeto() {
        let (e, d) = (format!("{ARQUIVOS}v1.10.0/{NOME}"), format!("sha256:{}", "A".repeat(64)));
        let n = ler(&pagina("v1.10.0", &e, &d), "1.9.3", ARQUIVOS).unwrap();
        assert_eq!((n.versao.as_str(), n.bytes, n.sha256), ("1.10.0", 5, "a".repeat(64)));
        for (tag, atual, endereco, digital) in [
            ("v1.10.0", "1.10.0", &*e, &*d),
            ("v1.2.0", "1.10.0", &e, &d),
            ("teste", "1.0.0", &e, &d),
            ("v2.0.0", "1.0.0", "https://exemplo.com/AfterClutch-Instalador.exe", &d),
            ("v2.0.0", "1.0.0", &e, "sha256:123"),
        ] {
            assert_eq!(ler(&pagina(tag, endereco, digital), atual, ARQUIVOS), None, "{tag} {endereco} {digital}");
        }
        assert_eq!(ler(&json!({"message": "API rate limit exceeded"}), "1.0.0", ARQUIVOS), None);
    }

    #[test]
    fn impressao_digital() {
        assert_eq!(sha256(b"abc").unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
