//! Liga a tela à gravação, que roda em outra linha deste mesmo programa.
//! Os ajustes ficam em `gravador.json`.

use serde_json::{json, Value};
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;

/// O que está salvo, ou nulo antes da primeira escolha.
pub fn ajustes(pasta: &Path) -> Value {
    fs::read(pasta.join("gravador.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null)
}

pub fn estado(pasta: &Path) -> Value {
    let ajustes = ajustes(pasta);
    let (clipes, _) = gravador::pastas::escolhidas(&ajustes);
    let ligado = gravador::ligado();
    json!({
        "tipo": "gravador", "aberto": ligado, "ajustes": ajustes,
        "pasta": clipes, "livre": gravador::pastas::livre(&clipes),
        "estado": gravador::estado(),
        "gravacao": gravador::estado_da_gravacao(), "aparece": gravador::o_que_aparece(), "nao_veio": gravador::janela_nao_veio(),
        "gravacoes": gravador::pastas::gravacoes(&ajustes),
    })
}

/// As webcams do PC. Só é chamado quando a pessoa liga a webcam ou abre os ajustes com ela ligada.
pub fn cameras() -> Value {
    json!({"tipo": "cameras", "itens": perguntar("--listar-cameras")})
}

/// Pergunta em um processo à parte, que termina logo e não deixa nada na memória.
fn perguntar(o_que: &str) -> Option<Value> {
    let s = Command::new(std::env::current_exe().ok()?).arg(o_que).creation_flags(0x0800_0000).output().ok()?;
    serde_json::from_slice(&s.stdout).ok()
}

/// Microfones, programas com som agora e o que este PC aguenta.
pub fn listar() -> Value {
    let v = perguntar("--listar").unwrap_or(json!({}));
    json!({"tipo": "gravador_lista", "microfones": v["microfones"], "mic_padrao": v["mic_padrao"], "programas": v["programas"], "pc": v["pc"],
        "jogos": gravador::jogos_abertos().into_iter().map(|(c, n)| json!({"chave": c, "nome": n})).collect::<Vec<_>>()})
}

pub fn salvar(pasta: &Path, ajustes: &Value) -> Result<(), String> {
    // Troca de uma vez só: a gravação nunca lê um arquivo pela metade.
    let novo = pasta.join("gravador.novo");
    fs::create_dir_all(pasta)
        .and_then(|_| fs::write(&novo, ajustes.to_string()))
        .and_then(|_| fs::rename(&novo, pasta.join("gravador.json")))
        .map_err(|e| format!("Não consegui salvar os ajustes: {e}"))?;
    gravador::reler();
    Ok(())
}
