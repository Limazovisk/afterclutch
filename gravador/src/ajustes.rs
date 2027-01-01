//! Escolhas do usuário, gravadas pela tela do AfterClutch em `gravador.json`.

use crate::audio::{AppTrack, AudioConfig};
use serde_json::Value;
use std::path::PathBuf;

const NAVEGADORES: [&str; 7] =
    ["brave.exe", "chrome.exe", "msedge.exe", "firefox.exe", "opera.exe", "vivaldi.exe", "zen.exe"];
const DISCORD: [&str; 4] = ["discord.exe", "discordptb.exe", "discordcanary.exe", "vesktop.exe"];
const JOGOS: [&str; 7] =
    ["redm*", "rdr2.exe", "fivem*", "gta5*", "rustclient.exe", "league of legends.exe", "robrun*"];

/// Meia hora.
pub const MAXIMO: u32 = 1800;

#[derive(Clone, PartialEq, Debug)]
pub struct Ajustes {
    pub ligado: bool,
    pub segundos: u32,
    /// Onde salvar os clipes. Vazio: `Vídeos\Clipes`.
    pub pasta: String,
    /// Qualidade: zero em qualquer uma usa o recomendado para este PC.
    pub altura: u32,
    pub fps: u32,
    pub mbps: u32,
    /// Tecla (código do Windows) e modificadores (Alt 1, Ctrl 2, Shift 4).
    pub tecla: u32,
    pub modificadores: u32,
    pub jogo: bool,
    pub discord: bool,
    pub microfone: bool,
    pub navegador: bool,
    /// Outros programas com som, pelo nome do executável.
    pub outros: Vec<String>,
    /// Vazio: o microfone padrão do Windows.
    pub mic: String,
    pub volume_mic: f32,
    /// O microfone só entra enquanto esta tecla ou botão do mouse está apertado.
    pub mic_segurar: bool,
    pub mic_tecla: u32,
    pub mic_modificadores: u32,
    /// Silencia o microfone só na live. A tecla só é ocupada durante ela.
    pub mudo_tecla: u32,
    pub mudo_modificadores: u32,
    /// Começa e para o gravador. Desligada, a tecla fica livre para os outros programas.
    pub gravar_atalho: bool,
    pub gravar_tecla: u32,
    pub gravar_modificadores: u32,
    /// O volume de cada som na live. O clipe não muda.
    pub sons_na_live: crate::mixer::Canais,
    /// E o de cada som na gravação.
    pub sons_na_gravacao: crate::mixer::Canais,
    /// As fontes externas ligadas: aparecem só na live.
    pub fontes: Vec<crate::fontes::Fonte>,
    /// Jogos que o usuário acrescentou.
    pub jogos: Vec<String>,
    /// Reconhecer sozinho jogos fora da lista, menos os que o usuário recusou.
    pub automatico: bool,
    pub ignorados: Vec<String>,
    pub com_windows: bool,
    /// Gravar tudo o que aparece na tela, com ou sem jogo aberto.
    pub tela: bool,
    /// A webcam só é aberta com isto ligado. `camera_id` vazio: a primeira que houver.
    pub camera: bool,
    pub camera_id: String,
    /// A webcam sai na própria imagem do clipe. Desligado: vai separada, para escolher o lugar no editor.
    pub camera_dentro: bool,
    pub camera_lugar: crate::camera::Lugar,
}

pub fn pasta() -> PathBuf {
    let base = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default());
    if cfg!(not(debug_assertions)) {
        return base.join("AfterClutch");
    }
    // Operado por script, outra ainda: a chave e os ajustes de quem testa à mão ficam como estão.
    base.join(if std::env::var_os("CORTA_FORA").is_some() { "AfterClutch-roteiro" } else { "AfterClutch-teste" })
}

fn minusculas(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|x| x.as_str()).map(|x| x.trim().to_lowercase()).filter(|x| !x.is_empty()).collect()
}

impl Ajustes {
    pub fn de(v: &Value) -> Self {
        let sim = |c: &str, padrao: bool| v[c].as_bool().unwrap_or(padrao);
        let num = |c: &str, padrao: u64, min: u64, max: u64| v[c].as_u64().unwrap_or(padrao).clamp(min, max) as u32;
        Self {
            ligado: sim("ligado", true),
            segundos: num("segundos", 120, 10, MAXIMO as u64),
            pasta: v["pasta"].as_str().unwrap_or("").into(),
            altura: num("altura", 0, 0, 4320),
            fps: num("fps", 0, 0, 60),
            // Sem "altura", o arquivo é da primeira versão, que só tinha a taxa fixa.
            mbps: if v["altura"].is_null() { 0 } else { num("mbps", 0, 0, 100) },
            tecla: num("tecla", 0x79, 1, 254), // F10
            modificadores: num("modificadores", 0, 0, 7),
            jogo: sim("jogo", true),
            discord: sim("discord", true),
            microfone: sim("microfone", true),
            navegador: sim("navegador", false),
            outros: minusculas(&v["outros"]),
            mic: v["mic"].as_str().unwrap_or("").into(),
            volume_mic: v["volume_mic"].as_f64().unwrap_or(1.0).clamp(0.0, 3.0) as f32,
            mic_segurar: sim("mic_segurar", false),
            mic_tecla: num("mic_tecla", 0x56, 1, 254), // V
            mic_modificadores: num("mic_modificadores", 0, 0, 7),
            mudo_tecla: num("mudo_tecla", 0x78, 1, 254), // F9
            mudo_modificadores: num("mudo_modificadores", 2, 0, 7), // com Ctrl
            gravar_atalho: sim("gravar_atalho", false),
            gravar_tecla: num("gravar_tecla", 0x79, 1, 254), // F10
            gravar_modificadores: num("gravar_modificadores", 2, 0, 7), // com Ctrl
            sons_na_live: crate::mixer::ler(&v["live_sons"]),
            sons_na_gravacao: crate::mixer::ler(&v["gravar_sons"]),
            fontes: crate::fontes::ler(&v["fontes"]),
            jogos: minusculas(&v["jogos"]),
            automatico: sim("automatico", true),
            ignorados: minusculas(&v["ignorados"]),
            com_windows: sim("com_windows", false),
            tela: sim("tela", false),
            camera: sim("camera", false),
            camera_id: v["camera_id"].as_str().unwrap_or("").into(),
            camera_dentro: sim("camera_dentro", true),
            camera_lugar: (|| {
                let n = |c: &str| v["camera_lugar"][c].as_f64().filter(|n| (0.0..=1.0).contains(n));
                Some((n("x")?, n("y")?, n("l")?))
            })(),
        }
    }

    pub fn ler() -> Self {
        let v = std::fs::read(pasta().join("gravador.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
        // Sem ajustes salvos, espera a pessoa ligar: nada é gravado antes disso.
        v.map_or_else(|| Self { ligado: false, ..Self::de(&Value::Null) }, |v| Self::de(&v))
    }

    /// Mudar só o tempo, a pasta, o lugar da webcam, o volume na live ou os alertas não atrapalha o que já está guardado.
    pub fn continua_gravando(&self, novos: &Self) -> bool {
        *self == Self { segundos: self.segundos, pasta: self.pasta.clone(), camera_lugar: self.camera_lugar, mudo_tecla: self.mudo_tecla, mudo_modificadores: self.mudo_modificadores, gravar_atalho: self.gravar_atalho, gravar_tecla: self.gravar_tecla, gravar_modificadores: self.gravar_modificadores, sons_na_live: self.sons_na_live.clone(), sons_na_gravacao: self.sons_na_gravacao.clone(), fontes: self.fontes.clone(), ..novos.clone() }
    }

    pub fn lista_de_jogos(&self) -> Vec<String> {
        JOGOS.iter().map(|x| x.to_string()).chain(self.jogos.iter().cloned()).collect()
    }

    /// A primeira faixa mistura tudo o que foi escolhido; depois vem uma por escolha.
    pub fn som(&self, jogos: Vec<String>) -> AudioConfig {
        let faixa = |nome: &str, exes: Vec<String>| AppTrack { name: nome.into(), exes };
        let textos = |l: &[&str]| l.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let mut apps = Vec::new();
        if self.jogo {
            apps.push(faixa("Jogo", jogos));
        }
        if self.discord {
            apps.push(faixa("Discord", textos(&DISCORD)));
        }
        if self.navegador {
            apps.push(faixa("Navegador", textos(&NAVEGADORES)));
        }
        for exe in &self.outros {
            apps.push(faixa(crate::rt::path::file_stem(exe), vec![exe.clone()]));
        }
        AudioConfig {
            system: false,
            system_device: String::new(),
            mic: self.microfone,
            mic_device: self.mic.clone(),
            mic_volume: self.volume_mic,
            mic_key: self.mic_segurar.then_some((self.mic_tecla, self.mic_modificadores)),
            separate: true,
            apps,
        }
    }
}

#[cfg(test)]
mod testes {
    use super::*;
    use serde_json::json;

    #[test]
    fn cada_escolha_vira_uma_faixa() {
        let nomes = |v: Value| Ajustes::de(&v).som(vec![]).track_names();
        assert_eq!(nomes(json!({})), ["Tudo", "Microfone", "Jogo", "Discord"]);
        assert_eq!(nomes(json!({"discord": false, "microfone": false})), ["Tudo", "Jogo"]);
        assert_eq!(
            nomes(json!({"discord": false, "navegador": true, "outros": ["Spotify.exe"]})),
            ["Tudo", "Microfone", "Jogo", "Navegador", "spotify"]
        );
        assert!(nomes(json!({"jogo": false, "discord": false, "microfone": false})).is_empty());
        let a = Ajustes::de(&json!({"segundos": 99999, "mbps": 0, "jogos": [" Doom.exe "]}));
        assert_eq!((a.segundos, a.mbps), (1800, 0));
        let b = Ajustes { segundos: 60, pasta: "D:\\Jogos".into(), ..a.clone() };
        assert!(a.continua_gravando(&b) && !a.continua_gravando(&Ajustes { mbps: 20, ..b }));
        let c = Ajustes::de(&json!({"camera": true, "camera_lugar": {"x": 0.1, "y": 0, "l": 0.3, "liga": true}}));
        assert!(c.camera_dentro && c.camera_lugar == Some((0.1, 0.0, 0.3)) && a.camera_lugar.is_none());
        assert!(c.continua_gravando(&Ajustes { camera_lugar: None, mudo_tecla: 65, ..c.clone() }) && !c.continua_gravando(&Ajustes { camera_dentro: false, ..c.clone() }));
        assert!(!c.gravar_atalho && c.continua_gravando(&Ajustes { gravar_atalho: true, gravar_tecla: 65, gravar_modificadores: 0, ..c.clone() }));
        assert!(c.continua_gravando(&Ajustes { sons_na_gravacao: crate::mixer::ler(&json!({"Jogo": {"m": true}})), ..c.clone() }));
        assert!(c.continua_gravando(&Ajustes { sons_na_live: crate::mixer::ler(&json!({"Jogo": {"v": 0.4}})), ..c.clone() }));
        let f = Ajustes::de(&json!({"camera": true, "camera_lugar": {"x": 0.1, "y": 0, "l": 0.3}, "fontes": [{"id": 1, "liga": true, "x": 0, "y": 0, "l": 0.5, "largura": 800, "altura": 600}]}));
        assert!(f.fontes.len() == 1 && c.continua_gravando(&f));
        assert_eq!(Ajustes::de(&json!({"mbps": 12})).mbps, 0);
        assert_eq!(Ajustes::de(&json!({"altura": 720, "mbps": 12})).mbps, 12);
        assert!(!a.tela && Ajustes::de(&json!({"tela": true})).tela);
        assert!(!a.camera && Ajustes::de(&json!({"camera": true})).camera);
        assert!(a.automatico && a.som(vec![]).mic_key.is_none());
        let m = Ajustes::de(&json!({"mic_segurar": true, "mic_tecla": 5, "mic_modificadores": 2}));
        assert_eq!(m.som(vec![]).mic_key, Some((5, 2)));
        assert!(crate::util::combina(&a.lista_de_jogos(), "doom.exe"));
    }
}
