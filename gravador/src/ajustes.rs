//! Escolhas do usuário, gravadas pela tela do AfterClutch em `gravador.json`.

use crate::audio::{AppTrack, AudioConfig};
use crate::mostrar::Uso;
use serde_json::Value;
use std::path::PathBuf;

/// Juntos na faixa "Navegador", ou cada um na sua, quando escolhido em `outros`.
pub const NAVEGADORES: [&str; 7] =
    ["brave.exe", "chrome.exe", "msedge.exe", "firefox.exe", "opera.exe", "vivaldi.exe", "zen.exe"];
pub const DISCORD: [&str; 4] = ["discord.exe", "discordptb.exe", "discordcanary.exe", "vesktop.exe"];
const JOGOS: [&str; 7] =
    ["redm*", "rdr2.exe", "fivem*", "gta5*", "rustclient.exe", "league of legends.exe", "robrun*"];

/// Meia hora.
pub const MAXIMO: u32 = 1800;

/// O que cada aba decide por conta própria: os clipes, a gravação e a live.
#[derive(Clone, PartialEq, Debug)]
pub struct Escolhas {
    /// Qualidade: zero em qualquer uma usa o recomendado para este PC.
    pub altura: u32,
    pub fps: u32,
    pub mbps: u32,
    pub jogo: bool,
    pub discord: bool,
    pub microfone: bool,
    /// Outros microfones além do principal: (identificação no Windows, nome).
    pub mics: Vec<(String, String)>,
    /// Com mais de um jogo aberto: os que têm faixa própria e os que ficam sem som. Os demais entram juntos em "Jogo".
    pub jogos_separados: Vec<String>,
    pub jogos_fora: Vec<String>,
    pub navegador: bool,
    /// Outros programas com som, pelo nome do executável.
    pub outros: Vec<String>,
    /// Tudo o que aparece na tela, com ou sem jogo aberto.
    pub tela: bool,
    /// A webcam só é aberta com isto ligado.
    pub camera: bool,
    /// Ela sai na própria imagem. Desligado: vai separada, para escolher o lugar no editor. A live só tem o primeiro.
    pub camera_dentro: bool,
    pub camera_lugar: crate::camera::Lugar,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Ajustes {
    /// Os clipes.
    pub ligado: bool,
    pub segundos: u32,
    /// Onde salvar os clipes. Vazio: `Vídeos\Clipes`.
    pub pasta: String,
    /// Tecla (código do Windows) e modificadores (Alt 1, Ctrl 2, Shift 4).
    pub tecla: u32,
    pub modificadores: u32,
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
    /// Vazio: a primeira câmera que houver.
    pub camera_id: String,
    pub clipe: Escolhas,
    pub gravacao: Escolhas,
    pub live: Escolhas,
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

/// As chaves de `Escolhas` no arquivo. As dos clipes ficam soltas nele; as outras, em "gravar" e "transmitir".
const DE_CADA_UM: [&str; 12] =
    ["altura", "fps", "mbps", "jogo", "discord", "microfone", "navegador", "outros", "tela", "camera", "camera_dentro", "camera_lugar"];

/// Até a versão 1.6 as três abas dividiam os ajustes dos clipes. Quem já usava começa com uma cópia deles em cada uma.
fn separar(v: &mut Value) -> bool {
    let Some(tudo) = v.as_object_mut().filter(|o| !o.contains_key("gravar") || !o.contains_key("transmitir")) else { return false };
    let mut copia: serde_json::Map<_, _> = DE_CADA_UM.iter().filter_map(|c| Some((c.to_string(), tudo.get(*c)?.clone()))).collect();
    // A primeira versão só tinha uma taxa fixa, que não é uma escolha.
    if !copia.contains_key("altura") {
        copia.remove("mbps");
    }
    let mut live = copia.clone();
    // A tela inteira dos clipes nunca foi ao ar sozinha, e a webcam separada também não.
    live.insert("tela".into(), false.into());
    let webcam = copia.get("camera") == Some(&true.into()) && copia.get("camera_dentro") != Some(&false.into());
    live.insert("camera".into(), webcam.into());
    live.insert("camera_dentro".into(), true.into());
    // A altura e a taxa da live já eram só dela.
    live.remove("altura");
    live.remove("mbps");
    tudo.entry("gravar").or_insert(copia.into());
    tudo.entry("transmitir").or_insert(live.into());
    true
}

/// Uma vez, ao abrir o programa.
pub fn atualizar() {
    let arquivo = pasta().join("gravador.json");
    let Some(mut v) = std::fs::read(&arquivo).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { return };
    if separar(&mut v) {
        let novo = pasta().join("gravador.novo");
        let r = std::fs::write(&novo, v.to_string()).and_then(|_| std::fs::rename(&novo, &arquivo));
        log!("ajustes: um para cada aba ({r:?})");
    }
}

impl Escolhas {
    fn de(v: &Value) -> Self {
        let sim = |c: &str, padrao: bool| v[c].as_bool().unwrap_or(padrao);
        let num = |c: &str, max: u64| v[c].as_u64().unwrap_or(0).min(max) as u32;
        Self {
            altura: num("altura", 4320),
            fps: num("fps", 60),
            // Sem "altura", o arquivo é da primeira versão, que só tinha a taxa fixa.
            mbps: if v["altura"].is_null() { 0 } else { num("mbps", 100) },
            jogo: sim("jogo", true),
            discord: sim("discord", true),
            microfone: sim("microfone", true),
            mics: v["mics"].as_array().into_iter().flatten().filter_map(|m| Some((m["id"].as_str()?.to_string(), m["nome"].as_str()?.to_string()))).collect(),
            jogos_separados: minusculas(&v["jogos_separados"]),
            jogos_fora: minusculas(&v["jogos_fora"]),
            navegador: sim("navegador", false),
            outros: minusculas(&v["outros"]),
            tela: sim("tela", false),
            camera: sim("camera", false),
            camera_dentro: sim("camera_dentro", true),
            camera_lugar: (|| {
                let n = |c: &str| v["camera_lugar"][c].as_f64().filter(|n| (0.0..=1.0).contains(n));
                Some((n("x")?, n("y")?, n("l")?))
            })(),
        }
    }

    /// A webcam vai em uma faixa à parte?
    pub fn faixa_da_camera(&self) -> bool {
        self.camera && !self.camera_dentro
    }
}

impl Ajustes {
    pub fn de(v: &Value) -> Self {
        let mut v = v.clone();
        separar(&mut v);
        let v = &v;
        let sim = |c: &str, padrao: bool| v[c].as_bool().unwrap_or(padrao);
        let num = |c: &str, padrao: u64, min: u64, max: u64| v[c].as_u64().unwrap_or(padrao).clamp(min, max) as u32;
        Self {
            ligado: sim("ligado", true),
            segundos: num("segundos", 120, 10, MAXIMO as u64),
            pasta: v["pasta"].as_str().unwrap_or("").into(),
            tecla: num("tecla", 0x79, 1, 254), // F10
            modificadores: num("modificadores", 0, 0, 7),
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
            camera_id: v["camera_id"].as_str().unwrap_or("").into(),
            clipe: Escolhas::de(v),
            gravacao: Escolhas::de(&v["gravar"]),
            live: Escolhas { altura: num("live_altura", 1080, 720, 1080), camera_dentro: true, ..Escolhas::de(&v["transmitir"]) },
        }
    }

    /// Sem ajustes salvos, o programa já abre esperando um jogo.
    pub fn ler() -> Self {
        let v = std::fs::read(pasta().join("gravador.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
        Self::de(&v.unwrap_or(Value::Null))
    }

    pub fn escolhas(&self, u: Uso) -> &Escolhas {
        match u {
            Uso::Clipe => &self.clipe,
            Uso::Gravacao => &self.gravacao,
            Uso::Live => &self.live,
        }
    }

    pub fn lista_de_jogos(&self) -> Vec<String> {
        JOGOS.iter().map(|x| x.to_string()).chain(self.jogos.iter().cloned()).collect()
    }

    /// A primeira faixa mistura tudo o que foi escolhido; depois vem uma por escolha.
    /// Os programas da faixa "Jogo" são procurados por quem grava, porque mudam com os jogos abertos.
    pub fn som(&self, u: Uso) -> AudioConfig {
        let e = self.escolhas(u);
        let faixa = |nome: &str, exes: Vec<String>| AppTrack { name: nome.into(), exes };
        let textos = |l: &[&str]| l.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let mut apps = Vec::new();
        if e.jogo {
            apps.push(faixa("Jogo", Vec::new()));
            for j in e.jogos_separados.iter().filter(|j| !e.jogos_fora.contains(j)) {
                apps.push(faixa(crate::rt::path::file_stem(j).trim_end_matches('*'), vec![j.clone()]));
            }
        }
        // Quem tem faixa própria não entra de novo na do grupo: o som dele sairia dobrado.
        let grupo = |l: &[&str]| textos(l).into_iter().filter(|n| !e.outros.contains(n)).collect::<Vec<_>>();
        if e.discord {
            apps.push(faixa("Discord", grupo(&DISCORD)));
        }
        if e.navegador {
            apps.push(faixa("Navegador", grupo(&NAVEGADORES)));
        }
        for exe in &e.outros {
            apps.push(faixa(crate::rt::path::file_stem(exe), vec![exe.clone()]));
        }
        AudioConfig {
            uso: u,
            system: false,
            system_device: String::new(),
            mic: e.microfone,
            mic_device: self.mic.clone(),
            mic_volume: self.volume_mic,
            mic_key: self.mic_segurar.then_some((self.mic_tecla, self.mic_modificadores)),
            separate: true,
            apps,
            mics: e.mics.clone(),
            jogos_fora: e.jogos_fora.clone(),
        }
    }
}

#[cfg(test)]
mod testes {
    use super::*;
    use serde_json::json;

    #[test]
    fn cada_escolha_vira_uma_faixa() {
        let nomes = |v: Value| Ajustes::de(&v).som(Uso::Clipe).track_names();
        assert_eq!(nomes(json!({})), ["Tudo", "Microfone", "Jogo", "Discord"]);
        assert_eq!(nomes(json!({"discord": false, "microfone": false})), ["Tudo", "Jogo"]);
        assert_eq!(
            nomes(json!({"discord": false, "navegador": true, "outros": ["Spotify.exe"]})),
            ["Tudo", "Microfone", "Jogo", "Navegador", "spotify"]
        );
        // Um navegador só, e nunca duas vezes.
        assert_eq!(nomes(json!({"discord": false, "outros": ["opera.exe", "Brave.exe"]})), ["Tudo", "Microfone", "Jogo", "opera", "brave"]);
        let dois = Ajustes::de(&json!({"navegador": true, "outros": ["Brave.exe"]})).som(Uso::Clipe).apps;
        assert_eq!(dois.iter().filter(|a| a.exes.contains(&"brave.exe".to_string())).count(), 1);
        // Dois jogos e dois microfones.
        assert_eq!(nomes(json!({"discord": false, "jogos_separados": ["redm*", "a.exe"], "jogos_fora": ["a.exe"], "mics": [{"id": "x", "nome": "USB"}, {"id": 1}]})), ["Tudo", "Microfone", "USB", "Jogo", "redm"]);
        assert_eq!(nomes(json!({"jogo": false, "discord": false, "microfone": false, "jogos_separados": ["a.exe"], "mics": [{"id": "x", "nome": "USB"}]})), ["Tudo", "USB"]);
        assert!(nomes(json!({"jogo": false, "discord": false, "microfone": false})).is_empty());
        let a = Ajustes::de(&json!({"segundos": 99999, "mbps": 0, "jogos": [" Doom.exe "]}));
        assert_eq!((a.segundos, a.clipe.mbps), (1800, 0));
        let c = Ajustes::de(&json!({"camera": true, "camera_lugar": {"x": 0.1, "y": 0, "l": 0.3, "liga": true}}));
        assert!(c.clipe.camera_dentro && c.clipe.camera_lugar == Some((0.1, 0.0, 0.3)) && a.clipe.camera_lugar.is_none() && !c.gravar_atalho);
        assert_eq!(Ajustes::de(&json!({"mbps": 12})).clipe.mbps, 0);
        assert_eq!(Ajustes::de(&json!({"altura": 720, "mbps": 12})).clipe.mbps, 12);
        assert!(!a.clipe.tela && Ajustes::de(&json!({"tela": true})).clipe.tela);
        assert!(!a.clipe.camera && Ajustes::de(&json!({"camera": true})).clipe.camera && a.ligado);
        assert!(a.automatico && a.som(Uso::Clipe).mic_key.is_none());
        let m = Ajustes::de(&json!({"mic_segurar": true, "mic_tecla": 5, "mic_modificadores": 2}));
        assert_eq!(m.som(Uso::Clipe).mic_key, Some((5, 2)));
        assert!(crate::util::combina(&a.lista_de_jogos(), "doom.exe"));
    }

    #[test]
    fn cada_aba_com_os_ajustes_dela() {
        // Quem já usava: uma cópia, sem pôr no ar a tela que só os clipes gravavam.
        let mut v = json!({"tela": true, "camera": true, "discord": false, "altura": 720, "mbps": 9, "live_altura": 1080, "segundos": 60});
        assert!(separar(&mut v) && !separar(&mut v));
        let a = Ajustes::de(&v);
        assert!(a.gravacao == a.clipe && a.clipe.tela && !a.live.tela && a.live.camera && !a.live.discord);
        assert_eq!((a.live.altura, a.live.mbps, a.gravacao.altura, a.segundos), (1080, 0, 720, 60));
        assert!(!Ajustes::de(&json!({"camera": true, "camera_dentro": false})).live.camera);
        // Daí em diante, mexer em uma não muda as outras.
        v["gravar"]["discord"] = true.into();
        v["camera"] = false.into();
        v["transmitir"]["outros"] = json!(["Spotify.exe"]);
        let b = Ajustes::de(&v);
        assert!(b.gravacao.discord && !b.clipe.discord && !b.live.discord && !b.clipe.camera && b.gravacao.camera && b.live.camera);
        assert_eq!(b.som(Uso::Live).track_names(), ["Tudo", "Microfone", "Jogo", "spotify"]);
        assert_eq!(b.som(Uso::Gravacao).track_names(), ["Tudo", "Microfone", "Jogo", "Discord"]);
        assert!(!separar(&mut Value::Null) && Ajustes::de(&Value::Null).ligado);
    }
}
