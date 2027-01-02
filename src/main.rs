#![windows_subsystem = "windows"]
//! AfterClutch: um programa só. A gravação (`gravador/`) roda enquanto ele estiver aberto, com o ícone
//! perto do relógio. A janela (tao + WebView2) é criada quando alguém a abre e desmontada ao fechar,
//! para não ocupar memória durante o jogo.

mod atualizar;
mod motor;
mod novidades;
mod ponte;
mod unica;

use gravador::pastas;
use motor::{Controle, Info};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::ffi::c_void;
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;
use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
use tao::platform::windows::{WindowBuilderExtWindows, WindowExtWindows};
use tao::window::{Icon, ResizeDirection, Theme, Window, WindowBuilder};
use wry::http::{header, Request, Response};
use wry::{MemoryUsageLevel, WebContext, WebView, WebViewBuilder, WebViewExtWindows};

const PAGINA: &str = include_str!("../ui/index.html");
/// Geist, da Vercel (licença OFL em `ui/fonte/OFL.txt`).
const FONTE: &[u8] = include_bytes!("../ui/fonte/Geist.woff2");
const ICONE: &[u8] = include_bytes!("../ui/icone-64.rgba");
const PEDACO: u64 = 2 * 1024 * 1024;

struct App {
    /// Só cresce: o número de um clipe continua o mesmo enquanto o programa está aberto.
    clipes: Mutex<Vec<PathBuf>>,
    /// Clipes abertos no editor. O primeiro dá o tamanho e a taxa de quadros da montagem.
    atual: Mutex<Vec<(usize, Info)>>,
    ultimo: Mutex<Option<PathBuf>>,
    exportando: AtomicBool,
    /// Vídeo que a janela deve abrir assim que carregar.
    abrir: Mutex<Option<PathBuf>>,
    ctl: Controle,
    /// O instalador da versão nova, já baixado e conferido.
    instalador: Mutex<Option<PathBuf>>,
    /// Versão a partir da qual a tela mostra o que mudou. Vazio depois de visto.
    novidades: Mutex<Option<String>>,
    /// A janela aberta, para prender nela a escolha de pasta. Zero sem janela.
    janela: AtomicIsize,
    envio: Mutex<EventLoopProxy<String>>,
}

impl App {
    fn mandar(&self, v: Value) {
        let _ = self.envio.lock().unwrap().send_event(v.to_string());
    }
    fn caminho(&self, id: usize) -> Option<PathBuf> {
        self.clipes.lock().unwrap().get(id).cloned()
    }
    fn registrar(&self, p: PathBuf) -> usize {
        let mut c = self.clipes.lock().unwrap();
        c.iter().position(|x| *x == p).unwrap_or_else(|| {
            c.push(p);
            c.len() - 1
        })
    }
}

use gravador::pasta_dados;

/// O programa se chamava Corta Clipe: traz os ajustes da pasta antiga, uma vez só.
fn trazer_ajustes() -> std::io::Result<()> {
    let nova = pasta_dados();
    let velha = nova.with_file_name(if cfg!(debug_assertions) { "CortaClipe-teste" } else { "CortaClipe" });
    if nova.exists() || !velha.exists() {
        return Ok(());
    }
    fs::rename(velha, nova)
}

fn modificado(p: &Path) -> u64 {
    fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

/// Procura vídeos numa pasta, sem as prévias que o Ascent gera.
fn procurar(pasta: &Path, dentro: bool, achados: &mut Vec<PathBuf>) {
    for e in fs::read_dir(pasta).into_iter().flatten().flatten() {
        let p = e.path();
        let nome = e.file_name().to_string_lossy().to_lowercase();
        if p.is_dir() {
            if dentro && nome != "previews" && nome != "thumbnails" {
                procurar(&p, dentro, achados);
            }
        } else if [".mp4", ".mkv", ".mov"].iter().any(|x| nome.ends_with(x)) {
            achados.push(p);
        }
    }
}

/// Duração de um MP4, lida direto do cabeçalho: abrir o ffprobe para cada clipe da lista seria lento.
fn duracao(p: &Path) -> Option<f64> {
    let mut f = File::open(p).ok()?;
    let mut fim = f.metadata().ok()?.len();
    let mut pos = 0;
    while pos + 16 <= fim {
        let mut c = [0u8; 40];
        f.seek(SeekFrom::Start(pos)).ok()?;
        f.read_exact(&mut c[..16]).ok()?;
        let n = |b: &[u8]| b.iter().fold(0u64, |a, &x| a << 8 | x as u64);
        let (tamanho, cabeca) = match n(&c[..4]) {
            0 => (fim - pos, 8),
            1 => (n(&c[8..16]), 16),
            t => (t, 8),
        };
        if tamanho < cabeca {
            return None;
        }
        match &c[4..8] {
            b"moov" => {
                fim = pos + tamanho;
                pos += cabeca;
                continue;
            }
            b"mvhd" => {
                f.seek(SeekFrom::Start(pos + cabeca)).ok()?;
                f.read_exact(&mut c[..32]).ok()?;
                let (escala, total) = if c[0] == 1 { (n(&c[20..24]), n(&c[24..32])) } else { (n(&c[12..16]), n(&c[16..20])) };
                return (escala > 0 && total > 0).then(|| total as f64 / escala as f64);
            }
            _ => pos += tamanho,
        }
    }
    None
}

/// Uma pasta que aparece na tela.
struct Pasta {
    caminho: PathBuf,
    origem: &'static str,
    /// Na pasta que a pessoa escolheu, só o que está solto nela: pode ser um disco inteiro.
    dentro: bool,
}

/// A pasta em uso, as que já foram usadas (os clipes delas continuam aparecendo) e as de fábrica.
fn todas() -> Vec<Pasta> {
    let a = ponte::ajustes(&pasta_dados());
    let antigas = a["pastas_antigas"].as_array().into_iter().flatten();
    let mut v = vec![Pasta { caminho: pastas::gravacoes(&Value::Null), origem: "Gravação", dentro: false }];
    for p in [&a["pasta"]].into_iter().chain(antigas).filter(|p| p.as_str().is_some_and(|p| !p.is_empty())) {
        let (clipes, editados) = pastas::escolhidas(&json!({"pasta": p}));
        // Antes das outras: uma gravação continua sendo gravação mesmo dentro da pasta dos clipes.
        v.insert(0, Pasta { caminho: pastas::gravacoes(&json!({"pasta": p})), origem: "Gravação", dentro: false });
        v.push(Pasta { caminho: clipes, origem: "AfterClutch", dentro: false });
        v.push(Pasta { caminho: editados, origem: "Exportado", dentro: false });
    }
    for (nome, origem) in [("Clipes", "AfterClutch"), ("Ascent", "Ascent"), ("Clipes editados", "Exportado")] {
        v.push(Pasta { caminho: pastas::videos().join(nome), origem, dentro: true });
    }
    v
}

/// A mesma pasta escrita de outro jeito continua a mesma.
fn chave(p: &Path) -> String {
    p.to_string_lossy().trim_end_matches('\\').to_lowercase()
}

/// A pessoa escolhe onde salvar. Os clipes que já existem ficam onde estão.
fn escolher_pasta(app: &App) {
    let (atual, _) = pastas::escolhidas(&ponte::ajustes(&pasta_dados()));
    let Some(p) = pastas::perguntar(app.janela.load(Ordering::Relaxed), &atual) else { return };
    let ocupada = ["Ascent", "Clipes editados"].iter().any(|x| p.starts_with(pastas::videos().join(x)));
    app.mandar(if ocupada {
        json!({"tipo": "pasta_ruim", "texto": "Essa pasta já guarda outros vídeos do AfterClutch ou do Ascent. Escolha outra ou crie uma nova."})
    } else if !pastas::aceita(&p) {
        json!({"tipo": "pasta_ruim", "texto": "O Windows não deixa salvar nessa pasta. Escolha outra ou crie uma nova."})
    } else if chave(&p) == chave(&pastas::padrao()) {
        json!({"tipo": "pasta", "caminho": ""})
    } else {
        json!({"tipo": "pasta", "caminho": p})
    });
}

fn listar(app: &App) {
    let mut itens = Vec::new();
    let mut vistos = HashSet::new();
    for Pasta { caminho, origem, dentro } in todas() {
        let mut v = Vec::new();
        procurar(&caminho, dentro, &mut v);
        for p in v.into_iter().filter(|p| !p.to_string_lossy().ends_with(".parcial.mp4") && !gravador::sendo_gravado(p) && vistos.insert(chave(p))) {
            let quando = modificado(&p);
            itens.push((quando, json!({
                "nome": p.file_stem().unwrap_or_default().to_string_lossy(),
                "origem": origem, "quando": quando, "duracao": duracao(&p),
                "bytes": fs::metadata(&p).map_or(0, |m| m.len()),
                "id": app.registrar(p),
            })));
        }
    }
    itens.sort_by_key(|(q, _)| std::cmp::Reverse(*q));
    let itens: Vec<Value> = itens.into_iter().map(|(_, v)| v).collect();
    app.mandar(json!({"tipo": "lista", "itens": itens}));
}

fn arquivo_tira(p: &Path) -> PathBuf {
    let mut h = DefaultHasher::new();
    (p, modificado(p)).hash(&mut h);
    pasta_dados().join("miniaturas").join(format!("{:016x}.jpg", h.finish()))
}

fn arquivo_camera(p: &Path) -> PathBuf {
    let nome = arquivo_tira(p).with_extension("mp4");
    pasta_dados().join("camera").join(nome.file_name().unwrap())
}

/// A imagem separada da câmera só serve enquanto o clipe está aberto no editor.
fn apagar_cameras(menos: Option<&Path>) {
    for f in fs::read_dir(pasta_dados().join("camera")).into_iter().flatten().flatten() {
        if Some(f.path().as_path()) != menos {
            let _ = fs::remove_file(f.path());
        }
    }
}

/// Abre o clipe no editor. Com `somar`, ele entra na montagem que já está aberta.
fn abrir(app: &App, id: usize, somar: bool) {
    let Some(p) = app.caminho(id) else { return };
    let info = match motor::ler(&p) {
        Ok(i) => i,
        Err(e) => return app.mandar(json!({"tipo": if somar { "nao_somou" } else { "erro" }, "id": id, "texto": e})),
    };
    let quadros = {
        let mut a = app.atual.lock().unwrap();
        if !somar {
            a.clear();
        }
        if !a.iter().any(|(n, _)| *n == id) {
            a.push((id, info.clone()));
        }
        motor::quadros_em(&info, &a[0].1)
    };
    app.mandar(json!({
        "tipo": if somar { "somado" } else { "aberto" }, "id": id,
        "nome": p.file_stem().unwrap_or_default().to_string_lossy(),
        "quadros": quadros, "fps": info.fps(),
        "largura": info.largura, "altura": info.altura, "faixas": info.faixas,
        "camera": info.camera.as_ref().map(|c| json!({"largura": c.largura, "altura": c.altura, "inicio": c.inicio})),
    }));
    let c = arquivo_camera(&p);
    if !somar {
        apagar_cameras(Some(&c));
    }
    if info.camera.is_some() {
        let _ = fs::create_dir_all(c.parent().unwrap());
        // Em uma gravação longa, essa cópia tem alguns gigas.
        let cabe = || pastas::livre(c.parent().unwrap()).is_none_or(|l| l > fs::metadata(&p).map_or(0, |m| m.len()));
        let ok = c.exists() || cabe() && motor::separar_camera(&p, &c).is_ok();
        app.mandar(json!({"tipo": "camera", "id": id, "ok": ok}));
    }
    // A onda e as miniaturas chegam depois: o vídeo já pode tocar.
    let segue = || app.atual.lock().unwrap().iter().any(|(n, _)| *n == id);
    if let Ok(o) = motor::onda(&p, &info, &segue) {
        app.mandar(json!({"tipo": "onda", "id": id, "picos": o}));
    }
    if !segue() {
        return;
    }
    let tira = arquivo_tira(&p);
    let _ = fs::create_dir_all(tira.parent().unwrap());
    if let Ok(n) = motor::miniaturas(&p, &info, &tira) {
        app.mandar(json!({"tipo": "tira", "id": id, "n": n}));
    }
}

/// Cada trecho chega como [primeiro quadro, quadro final, número do clipe].
fn ler_trechos(v: &Value, abertos: &[(usize, Info)]) -> Vec<motor::Trecho> {
    let lugar = |id: u64| abertos.iter().position(|(n, _)| *n as u64 == id).unwrap_or(usize::MAX);
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| Some((lugar(t[2].as_u64()?), t[0].as_u64()?, t[1].as_u64()?)))
        .collect()
}

/// Avisa a tela só quando a porcentagem muda.
fn progresso(app: &App) -> impl Fn(f64) + '_ {
    let ultimo = Mutex::new(-1i64);
    move |x| {
        let pct = (x * 100.0) as i64;
        let mut u = ultimo.lock().unwrap();
        if pct != *u {
            *u = pct;
            app.mandar(json!({"tipo": "progresso", "pct": pct}));
        }
    }
}

fn exportar(app: &App, m: &Value) {
    let abertos = app.atual.lock().unwrap().clone();
    if abertos.is_empty() {
        return;
    }
    if app.exportando.swap(true, Ordering::SeqCst) {
        return;
    }
    app.ctl.reiniciar();
    let limite = m["limite"].as_u64();
    let trechos = ler_trechos(&m["trechos"], &abertos);
    let varios = trechos.iter().any(|t| t.0 != trechos[0].0);
    let sufixo = match (varios, limite) {
        (false, None) => "editado".into(),
        (false, Some(mb)) => format!("Discord {mb}MB"),
        (true, None) => "montagem".into(),
        (true, Some(mb)) => format!("montagem Discord {mb}MB"),
    };
    // `sons`: as faixas que ficam em cada clipe, pelo número dele. Sem o clipe na lista, ficam todas.
    let sons = |id: usize| {
        let v = m["sons"][id.to_string()].as_array()?;
        Some(v.iter().filter_map(|x| x.as_u64()).map(|x| x as usize).collect())
    };
    let fontes: Vec<motor::Fonte> = abertos
        .iter()
        .map(|(id, info)| {
            let mut info = info.clone();
            if let (Some(c), Some(l)) = (info.camera.as_mut(), m["camera"]["l"].as_f64()) {
                let n = |k: &str| m["camera"][k].as_f64().unwrap_or(0.0);
                c.lugar = Some(motor::Lugar { x: n("x"), y: n("y"), l });
            }
            motor::Fonte { arquivo: app.caminho(*id).unwrap_or_default(), info, sons: sons(*id) }
        })
        .collect();
    let (_, mut destino) = pastas::escolhidas(&ponte::ajustes(&pasta_dados()));
    if !pastas::aceita(&destino) {
        // Disco desligado: exporta na pasta de fábrica em vez de falhar.
        destino = pastas::escolhidas(&Value::Null).1;
    }
    let r = motor::exportar(
        &fontes,
        &trechos,
        limite.map(|mb| mb * 1_000_000),
        &sufixo,
        &destino,
        &app.ctl,
        &progresso(app),
    );
    app.exportando.store(false, Ordering::SeqCst);
    match r {
        Ok(s) => {
            let i = motor::ler(&s).ok();
            app.mandar(json!({
                "tipo": "pronto",
                "nome": s.file_name().unwrap_or_default().to_string_lossy(),
                "bytes": fs::metadata(&s).map_or(0, |x| x.len()),
                "altura": i.as_ref().map(|x| x.altura),
                "fps": i.as_ref().map(|x| x.fps().round()),
            }));
            *app.ultimo.lock().unwrap() = Some(s);
            listar(app);
        }
        Err(e) if e == "cancelado" => app.mandar(json!({"tipo": "cancelado"})),
        Err(e) => app.mandar(json!({"tipo": "erro", "texto": e})),
    }
}

/// O clipe pedido pela tela ou, sem número, o último exportado.
fn escolhido(app: &App, m: &Value) -> Option<PathBuf> {
    match m["id"].as_u64() {
        Some(id) => app.caminho(id as usize),
        None => app.ultimo.lock().unwrap().clone(),
    }
}

/// Os clipes de `ids`; sem essa lista, o de `id` ou o último exportado.
fn varios(app: &App, m: &Value) -> Vec<PathBuf> {
    match m["ids"].as_array() {
        Some(ids) => ids.iter().filter_map(|i| app.caminho(i.as_u64()? as usize)).collect(),
        None => escolhido(app, m).into_iter().collect(),
    }
}

#[repr(C)]
struct Operacao {
    janela: *mut c_void,
    funcao: u32,
    de: *const u16,
    para: *const u16,
    opcoes: u16,
    abortada: i32,
    mapa: *mut c_void,
    titulo: *const u16,
}

#[link(name = "shell32")]
extern "system" {
    fn SHFileOperationW(o: *mut Operacao) -> i32;
}

/// Um arquivo preso por outro programa faria o Windows parar no meio da lista e abrir uma janela dele.
fn preso(p: &Path) -> bool {
    const APAGAR: u32 = 0x0001_0000;
    fs::OpenOptions::new().access_mode(APAGAR).share_mode(7).open(p).is_err()
}

/// Manda para a Lixeira, todos de uma vez. Só o que este programa criou: os do Ascent são da biblioteca dele.
fn excluir(app: &App, m: &Value) {
    let minhas: Vec<Pasta> = todas().into_iter().filter(|x| x.origem != "Ascent").collect();
    let minha = |p: &Path| minhas.iter().any(|x| if x.dentro { p.starts_with(&x.caminho) } else { p.parent() == Some(&x.caminho) });
    let (presos, livres): (Vec<_>, Vec<_>) = varios(app, m)
        .into_iter()
        .filter(|p| p.exists() && minha(p))
        .partition(|p| preso(p));
    if !livres.is_empty() {
        lixeira(&livres);
    }
    let ficaram = livres.iter().filter(|p| p.exists()).count();
    app.mandar(json!({"tipo": "excluidos", "n": livres.len() - ficaram, "presos": presos.len() + ficaram}));
    listar(app);
}

fn lixeira(arquivos: &[PathBuf]) {
    let mut de: Vec<u16> = arquivos.iter().flat_map(|p| p.as_os_str().encode_wide().chain([0])).collect();
    de.push(0);
    const APAGAR: u32 = 3;
    // Permite desfazer, sem perguntar de novo, mas avisa se o arquivo não couber na Lixeira.
    const OPCOES: u16 = 0x40 | 0x10 | 0x4 | 0x4000;
    let mut o = Operacao {
        janela: std::ptr::null_mut(), funcao: APAGAR, de: de.as_ptr(), para: std::ptr::null(),
        opcoes: OPCOES, abortada: 0, mapa: std::ptr::null_mut(), titulo: std::ptr::null(),
    };
    unsafe { SHFileOperationW(&mut o) };
}

/// Coloca os arquivos na área de transferência, para colar no Discord com Ctrl+V.
fn copiar(app: &App, m: &Value) {
    let v = varios(app, m);
    if v.is_empty() {
        return;
    }
    // "|" não pode existir em nome de arquivo no Windows.
    let juntos = v.iter().map(|p| p.as_os_str()).collect::<Vec<_>>().join(std::ffi::OsStr::new("|"));
    let ok = Command::new("powershell.exe")
        .creation_flags(0x0800_0000)
        .args(["-NoProfile", "-NonInteractive", "-Command", "Set-Clipboard -LiteralPath $env:CORTA_CLIPE.Split('|') -ErrorAction Stop"])
        .env("CORTA_CLIPE", juntos)
        .status()
        .is_ok_and(|s| s.success());
    app.mandar(json!({"tipo": "copiado", "ok": ok, "n": v.len()}));
}

fn plano(app: &App, m: &Value) {
    let abertos = app.atual.lock().unwrap().clone();
    let Some((_, mut info)) = abertos.first().cloned() else { return };
    // Um clipe com som já basta para o arquivo levar som.
    if let Some((_, i)) = abertos.iter().find(|(_, i)| !i.faixas.is_empty()) {
        info.faixas = i.faixas.clone();
    }
    let seg = m["quadros"].as_u64().unwrap_or(0) as f64 / info.fps();
    let mb = m["limite"].as_u64().unwrap_or(20);
    if seg <= 0.0 {
        return;
    }
    app.mandar(match motor::planejar(&info, seg, mb * 1_000_000) {
        Ok(p) => json!({
            "tipo": "plano", "altura": p.altura,
            "fps": if p.fps30 { 30.0 } else { info.fps().round() },
        }),
        Err(e) => json!({"tipo": "plano", "erro": e}),
    });
}

fn procurar_versao(app: &App) {
    let pronta = app.instalador.lock().unwrap().is_some();
    app.mandar(match atualizar::procurar() {
        Ok(n) => json!({"tipo": "versao", "atual": atualizar::ATUAL, "nova": n.map(|n| n.versao), "pronta": pronta}),
        Err(e) => {
            gravador::anotar(&format!("versao: {e}"));
            json!({"tipo": "versao", "atual": atualizar::ATUAL, "erro": true})
        }
    });
}

/// Baixa a versão nova. A troca só acontece quando a pessoa manda reiniciar.
fn baixar_versao(app: &App) {
    static UMA: Mutex<()> = Mutex::new(());
    let Ok(_vez) = UMA.try_lock() else { return };
    let r = match atualizar::procurar() {
        Ok(Some(n)) => atualizar::baixar(&n, &pasta_dados().join("atualizacao"), |pct| {
            app.mandar(json!({"tipo": "baixando", "pct": pct.min(99)}));
        }),
        Ok(None) => Err("não há versão nova".into()),
        Err(e) => Err(e),
    };
    match r {
        Ok(p) => {
            *app.instalador.lock().unwrap() = Some(p);
            app.mandar(json!({"tipo": "baixou"}));
        }
        Err(e) => {
            gravador::anotar(&format!("atualizacao: {e}"));
            app.mandar(json!({"tipo": "baixou", "erro": true}));
        }
    }
}

fn plataforma(m: &Value) -> gravador::Plataforma {
    m["plataforma"].as_str().and_then(gravador::Plataforma::de).unwrap_or(gravador::Plataforma::Twitch)
}

/// Em quais plataformas há chave guardada.
fn chaves() -> Value {
    gravador::Plataforma::TODAS.iter().map(|&p| (p.id().to_string(), json!(gravador::tem_chave(p)))).collect::<serde_json::Map<_, _>>().into()
}

fn receber(app: &Arc<App>, texto: &str) {
    let Ok(m) = serde_json::from_str::<Value>(texto) else { return };
    let app = app.clone();
    // Na ordem em que a tela mandou: em linhas separadas, um ajuste antigo podia chegar por último.
    if m["cmd"] == "gravador_salvar" {
        if let Err(e) = ponte::salvar(&pasta_dados(), &m["ajustes"]) {
            app.mandar(json!({"tipo": "gravador_erro", "texto": e}));
        }
        return;
    }
    std::thread::spawn(move || match m["cmd"].as_str().unwrap_or("") {
        "inicio" => {
            listar(&app);
            let pedido = app.abrir.lock().unwrap().take();
            if let Some(p) = pedido {
                let id = app.registrar(p);
                abrir(&app, id, false);
                // Com um vídeo pedido, o que mudou fica para a próxima vez que a janela abrir.
                return;
            }
            let desde = app.novidades.lock().unwrap().clone();
            if let Some(d) = desde {
                app.mandar(json!({"tipo": "novidades", "desde": d}));
            }
        }
        "novidades_vistas" => {
            if app.novidades.lock().unwrap().take().is_some() {
                novidades::marcar(&pasta_dados());
            }
        }
        "listar" => listar(&app),
        "abrir" | "somar" => abrir(&app, m["id"].as_u64().unwrap_or(u64::MAX) as usize, m["cmd"] == "somar"),
        "plano" => plano(&app, &m),
        "exportar" => exportar(&app, &m),
        "cancelar" => app.ctl.cancelar(),
        "gravador" => app.mandar(ponte::estado(&pasta_dados())),
        "cameras" => app.mandar(ponte::cameras()),
        "largar" => apagar_cameras(None),
        "gravador_listar" => app.mandar(ponte::listar()),
        "versao" => procurar_versao(&app),
        "baixar_versao" => baixar_versao(&app),
        "live" => app.mandar(json!({"tipo": "live", "tem": chaves(), "ar": gravador::estado_da_live()})),
        "live_entrar" => {
            let canais: Vec<_> = m["plataformas"].as_array().into_iter().flatten().filter_map(|p| gravador::Plataforma::de(p.as_str()?)).collect();
            let r = gravador::entrar_ao_vivo(&canais, m["altura"].as_u64().unwrap_or(1080) as u32, m["kbps"].as_u64().unwrap_or(0) as u32, m["ensaio"].as_bool().unwrap_or(true));
            if let Err((e, p)) = r {
                app.mandar(json!({"tipo": "live_ar", "v": {"fase": "fim", "motivo": e, "plataforma": p.id()}}));
                return;
            }
            // Acompanha até o fim, com a janela aberta ou não.
            loop {
                let v = gravador::estado_da_live();
                let fim = v["fase"] == "fim";
                app.mandar(json!({"tipo": "live_ar", "v": v}));
                if fim {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }
        "live_sair" => gravador::sair_do_ar(),
        "gravar" => gravador::gravar(m["sim"].as_bool().unwrap_or(false)),
        "janelas" => app.mandar(json!({"tipo": "janelas", "itens": gravador::janelas()})),
        "aparecer" => {
            let ok = gravador::trocar_imagem(m["uso"].as_str().unwrap_or(""), m["qual"].as_str().unwrap_or(""), m["id"].as_i64().unwrap_or(0) as isize);
            app.mandar(json!({"tipo": "aparece", "v": gravador::o_que_aparece(), "ok": ok}));
        }
        "live_juntar" => {
            if let Err(e) = gravador::juntar_canal(plataforma(&m)) {
                app.mandar(json!({"tipo": "live_nao_juntou", "plataforma": m["plataforma"], "motivo": e}));
            }
        }
        "live_tirar" => gravador::tirar_canal(plataforma(&m)),
        "live_mudo" => gravador::silenciar(Some(m["mudo"].as_bool().unwrap_or(true))),
        "volume" => gravador::mudar_volume(m["uso"].as_str().unwrap_or(""), m["nome"].as_str().unwrap_or(""), &m["canal"]),
        // Com a janela atrás do jogo, ninguém está vendo as barras: o som deixa de ser medido.
        "niveis" if coberta() => {}
        "niveis" => app.mandar(json!({"tipo": "niveis", "uso": m["uso"], "n": gravador::niveis(m["uso"].as_str().unwrap_or(""))})),
        "fontes" => app.mandar(json!({"tipo": "fontes", "v": gravador::estado_das_fontes()})),
        "fonte_guardar" => {
            let id = m["id"].as_u64().unwrap_or(0) as u32;
            app.mandar(match gravador::guardar_fonte(id, m["link"].as_str().unwrap_or("")) {
                Ok(site) => json!({"tipo": "fonte", "id": id, "site": site}),
                Err(e) => json!({"tipo": "fonte", "id": id, "erro": e}),
            });
        }
        "fonte_apagar" => gravador::apagar_fonte(m["id"].as_u64().unwrap_or(0) as u32),
        "fonte_lugar" => {
            let n = |c: &str| m[c].as_f64().unwrap_or(-1.0);
            gravador::mover_fonte(m["id"].as_u64().unwrap_or(0) as u32, n("x"), n("y"), n("l"));
        }
        "live_chave" => {
            let r = gravador::guardar_chave(plataforma(&m), m["chave"].as_str().unwrap_or(""), m["servidor"].as_str().unwrap_or(""));
            app.mandar(json!({"tipo": "live", "tem": chaves(), "erro": r.err()}));
        }
        "live_apagar" => {
            gravador::parar_teste_da_live();
            gravador::apagar_chave(plataforma(&m));
            app.mandar(json!({"tipo": "live", "tem": chaves()}));
        }
        "live_onde" => {
            let _ = Command::new("explorer.exe").arg(plataforma(&m).painel()).spawn();
        }
        "live_testar" => {
            let fim = gravador::testar_live(m["altura"].as_u64().unwrap_or(1080) as u32, m["kbps"].as_u64().unwrap_or(0) as u32, |v| app.mandar(json!({"tipo": "live_teste", "v": v})));
            if !fim.is_null() {
                app.mandar(json!({"tipo": "live_teste", "v": fim}));
            }
        }
        "live_parar" => gravador::parar_teste_da_live(),
        "copiar" => copiar(&app, &m),
        "excluir" => excluir(&app, &m),
        "janela" => {
            let _ = app.envio.lock().unwrap().send_event(format!("janela:{}", m["acao"].as_str().unwrap_or("")));
        }
        "pasta" => {
            let a = ponte::ajustes(&pasta_dados());
            let mut p = if m["gravacoes"] == true { pastas::gravacoes(&a) } else { pastas::escolhidas(&a).0 };
            if fs::create_dir_all(&p).is_err() {
                p = pastas::padrao();
                let _ = fs::create_dir_all(&p);
            }
            let _ = Command::new("explorer.exe").arg(p).spawn();
        }
        // Endereço fixo aqui: a página não escolhe o que abrir.
        "github" => {
            let _ = Command::new("explorer.exe").arg("https://github.com/Limazovisk").spawn();
        }
        "escolher_pasta" => escolher_pasta(&app),
        "mostrar" => {
            if let Some(p) = escolhido(&app, &m) {
                let _ = Command::new("explorer.exe")
                    .raw_arg(format!("/select,\"{}\"", p.display()))
                    .spawn();
            }
        }
        _ => {}
    });
}

type Resposta = Response<Cow<'static, [u8]>>;

fn resposta(codigo: u16, tipo: &str, corpo: Vec<u8>) -> Resposta {
    Response::builder()
        .status(codigo)
        .header(header::CONTENT_TYPE, tipo)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Cow::Owned(corpo))
        .unwrap()
}

/// Entrega o vídeo em pedaços, como o player pede, sem carregar o arquivo inteiro.
fn servir_video(p: &Path, faixa: Option<&str>) -> std::io::Result<Resposta> {
    let mut f = File::open(p)?;
    let total = f.metadata()?.len();
    let (a, b) = faixa
        .and_then(|t| t.strip_prefix("bytes="))
        .and_then(|t| t.split_once('-'))
        .map_or((0, None), |(a, b)| match a.parse::<u64>() {
            Ok(a) => (a, b.parse::<u64>().ok()),
            // "bytes=-500": os últimos 500 bytes.
            Err(_) => (total.saturating_sub(b.parse().unwrap_or(0)), None),
        });
    if a >= total {
        return Ok(Response::builder()
            .status(416)
            .header(header::CONTENT_RANGE, format!("bytes */{total}"))
            .body(Cow::Owned(vec![]))
            .unwrap());
    }
    let b = b.unwrap_or(total - 1).min(total - 1).min(a + PEDACO - 1).max(a);
    let mut corpo = vec![0; (b - a + 1) as usize];
    f.seek(SeekFrom::Start(a))?;
    f.read_exact(&mut corpo)?;
    Ok(Response::builder()
        .status(206)
        .header(header::CONTENT_TYPE, "video/mp4")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, corpo.len())
        .header(header::CONTENT_RANGE, format!("bytes {a}-{b}/{total}"))
        .body(Cow::Owned(corpo))
        .unwrap())
}

/// A janela em uso é outra e fica por cima desta inteira.
fn coberta() -> bool {
    // Nos testes, a janela em uso é sempre outra: lá, só confere quando o teste pede.
    if cfg!(debug_assertions) && std::env::var_os("CORTA_FORA").is_some() && std::env::var_os("CORTA_COBERTA").is_none() {
        return false;
    }
    let (nossa, mut a, mut b) = (HWND.load(Ordering::Relaxed), [0i32; 4], [0i32; 4]);
    unsafe {
        let frente = GetForegroundWindow();
        frente != 0 && frente != nossa && GetWindowRect(nossa, a.as_mut_ptr()) != 0 && GetWindowRect(frente, b.as_mut_ptr()) != 0 && tapa(b, a)
    }
}

/// `b` tapa `a` por inteiro? Com folga: maximizada, a janela passa alguns pontos da borda da tela.
fn tapa(b: [i32; 4], a: [i32; 4]) -> bool {
    b[0] <= a[0] + 12 && b[1] <= a[1] + 12 && b[2] >= a[2] - 12 && b[3] >= a[3] - 12
}

fn servir(app: &App, r: &Request<Vec<u8>>) -> Resposta {
    let nada = || resposta(404, "text/plain", vec![]);
    let partes: Vec<&str> = r.uri().path().trim_matches('/').split('/').collect();
    let clipe = partes
        .get(1)
        .and_then(|x| x.parse().ok())
        .and_then(|id| app.caminho(id));
    match (partes[0], clipe) {
        ("", _) => resposta(200, "text/html; charset=utf-8", PAGINA.into()),
        ("fonte", _) => resposta(200, "font/woff2", FONTE.into()),
        ("video", Some(p)) => {
            let faixa = r.headers().get(header::RANGE).and_then(|h| h.to_str().ok());
            servir_video(&p, faixa).unwrap_or_else(|_| nada())
        }
        ("camera", Some(p)) => {
            let faixa = r.headers().get(header::RANGE).and_then(|h| h.to_str().ok());
            servir_video(&arquivo_camera(&p), faixa).unwrap_or_else(|_| nada())
        }
        // A webcam ao vivo, nos ajustes. Com a janela minimizada, ninguém está vendo: a câmera fecha.
        ("previa", _) if unsafe { IsIconic(HWND.load(Ordering::Relaxed)) } == 0 => {
            match gravador::previa_da_camera(partes.get(1).and_then(|n| n.parse().ok()).unwrap_or(0)) {
                Ok(q) => resposta(200, "application/octet-stream", q.to_vec()),
                Err(t) => resposta(200, "text/plain; charset=utf-8", t.into()),
            }
        }
        // A prévia da gravação ou da live. Com a janela minimizada ou atrás do jogo, ninguém está vendo: ela para.
        ("aovivo", _) if unsafe { IsIconic(HWND.load(Ordering::Relaxed)) } == 0 && !coberta() => {
            gravador::previa_de(partes.get(1).copied().unwrap_or("")).map_or_else(|| resposta(200, "text/plain", vec![]), |q| resposta(200, "application/octet-stream", q))
        }
        ("aovivo", _) => resposta(200, "text/plain", b"coberta".to_vec()),
        ("tira", Some(p)) => fs::read(arquivo_tira(&p)).map_or_else(|_| nada(), |b| resposta(200, "image/jpeg", b)),
        ("capa", Some(p)) => {
            let nome = format!("{}.jpg", p.file_stem().unwrap_or_default().to_string_lossy());
            let mut capa = p.parent().unwrap().join("Thumbnails").join(nome);
            if !capa.exists() {
                // Uma por vez: a lista pede todas juntas.
                static FILA: Mutex<()> = Mutex::new(());
                let _vez = FILA.lock();
                capa = arquivo_tira(&p).with_extension("capa.jpg");
                if !capa.exists() {
                    let _ = fs::create_dir_all(capa.parent().unwrap());
                    let _ = motor::capa(&p, &capa);
                }
            }
            fs::read(capa).map_or_else(|_| nada(), |b| resposta(200, "image/jpeg", b))
        }
        _ => nada(),
    }
}

/// A janela aberta, para saber se está minimizada.
static HWND: AtomicIsize = AtomicIsize::new(0);

#[link(name = "user32")]
extern "system" {
    fn IsIconic(janela: isize) -> i32;
    fn GetForegroundWindow() -> isize;
    fn GetWindowRect(janela: isize, onde: *mut i32) -> i32;
}

#[link(name = "dwmapi")]
extern "system" {
    fn DwmSetWindowAttribute(janela: isize, atributo: u32, valor: *const u32, tamanho: u32) -> i32;
}

/// Cantos redondos e borda na cor da tela (Windows 11; nos outros não faz nada).
fn enfeitar(janela: isize) {
    const CANTOS: u32 = 33;
    const BORDA: u32 = 34;
    let (redondo, cor) = (2u32, 0x0032_292A_u32); // #2a2932 na ordem azul, verde, vermelho
    unsafe {
        DwmSetWindowAttribute(janela, CANTOS, &redondo, 4);
        DwmSetWindowAttribute(janela, BORDA, &cor, 4);
    }
}

/// A janela não tem a barra do Windows: a tela desenha os botões e pede cada movimento.
fn mover_janela(j: &Window, acao: &str) {
    use ResizeDirection::*;
    let lado = match acao {
        "minimizar" => return j.set_minimized(true),
        "maximizar" => return j.set_maximized(!j.is_maximized()),
        "arrastar" => {
            let _ = j.drag_window();
            return;
        }
        "n" => North, "s" => South, "l" => East, "o" => West,
        "nl" => NorthEast, "no" => NorthWest, "sl" => SouthEast, "so" => SouthWest,
        _ => return,
    };
    let _ = j.drag_resize_window(lado);
}

/// A ordem importa: a página é desmontada antes da janela.
struct Janela {
    tela: WebView,
    _contexto: WebContext,
    janela: Window,
}

fn abrir_janela(app: &Arc<App>, alvo: &EventLoopWindowTarget<String>) -> Result<Janela, String> {
    let janela = WindowBuilder::new()
        .with_title("AfterClutch")
        .with_inner_size(LogicalSize::new(1366.0, 860.0))
        .with_min_inner_size(LogicalSize::new(1000.0, 640.0))
        .with_decorations(false)
        .with_undecorated_shadow(true)
        .with_theme(Some(Theme::Dark))
        .with_window_icon(Icon::from_rgba(ICONE.to_vec(), 64, 64).ok());
    // Teste com o PC em uso: abre fora da tela, sem tirar o foco de ninguém.
    #[cfg(debug_assertions)]
    let janela = if std::env::var_os("CORTA_FORA").is_some() {
        janela.with_focused(false).with_position(tao::dpi::PhysicalPosition::new(-6000, -6000))
    } else {
        janela
    };
    let janela = janela.build(alvo).map_err(|e| e.to_string())?;
    HWND.store(janela.hwnd() as isize, Ordering::Relaxed);
    enfeitar(janela.hwnd() as isize);

    // Pasta separada no teste: o WebView2 não abre a mesma com opções diferentes.
    let interna = if cfg!(debug_assertions) { "webview-teste" } else { "webview" };
    let mut contexto = WebContext::new(Some(pasta_dados().join(interna)));
    let (a1, a2) = (app.clone(), app.clone());
    let tela = WebViewBuilder::new_with_web_context(&mut contexto);
    // Só na compilação de teste, e com a janela fora da tela: permite operar por script.
    // Com uma pessoa usando, a porta fica fechada: por ela, outro programa leria a chave digitada.
    #[cfg(debug_assertions)]
    let tela = if std::env::var_os("CORTA_FORA").is_some() {
        wry::WebViewBuilderExtWindows::with_additional_browser_args(tela, "--remote-debugging-port=9377 --remote-allow-origins=*")
    } else {
        tela
    };
    let tela = tela
        .with_background_color((18, 16, 24, 255))
        .with_asynchronous_custom_protocol("app".into(), move |_, pedido, responder| {
            let app = a1.clone();
            std::thread::spawn(move || responder.respond(servir(&app, &pedido)));
        })
        .with_ipc_handler(move |m: Request<String>| receber(&a2, m.body()))
        .with_url("app://localhost/")
        .build(&janela)
        .map_err(|e| format!("O WebView2, que vem com o Windows, não abriu: {e}"))?;
    Ok(Janela { tela, _contexto: contexto, janela })
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("--listar") => return gravador::listar(),
        Some("--listar-cameras") => return gravador::listar_cameras(),
        Some("--testar") if args.len() == 4 => return gravador::testar(args[2].parse().unwrap_or(5), Path::new(&args[3])),
        _ => {}
    }
    // Aberto junto com o Windows: só o ícone, sem janela.
    let escondido = args.get(1).is_some_and(|a| a == "--escondido");
    if trazer_ajustes().is_err() {
        return unica::dizer("O AfterClutch é o novo nome do Corta Clipe, que ainda está aberto.\n\nFeche o Corta Clipe pelo ícone perto do relógio e abra o AfterClutch de novo.");
    }
    let _ = fs::create_dir_all(pasta_dados());
    let Some(sinal) = unica::primeira(&pasta_dados(), escondido) else { return };
    apagar_cameras(None);
    // O instalador da última atualização já fez o trabalho dele. Quando é ele que abre esta versão,
    // ainda está fechando, e o Windows só deixa apagar depois.
    std::thread::spawn(|| {
        let sobra = pasta_dados().join("atualizacao");
        for _ in 0..30 {
            if !sobra.exists() || fs::remove_dir_all(&sobra).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    });
    let laco = EventLoopBuilder::<String>::with_user_event().build();
    let app = Arc::new(App {
        clipes: Mutex::default(),
        atual: Mutex::default(),
        ultimo: Mutex::default(),
        exportando: AtomicBool::new(false),
        abrir: Mutex::new(unica::argumento()),
        ctl: Controle::default(),
        instalador: Mutex::default(),
        novidades: Mutex::new(novidades::desde(&pasta_dados())),
        janela: AtomicIsize::new(0),
        envio: Mutex::new(laco.create_proxy()),
    });
    sinal.ouvir(laco.create_proxy());
    let envio = Mutex::new(laco.create_proxy());
    gravador::iniciar(move |p| {
        let m = match p {
            gravador::Pedido::Abrir => "janela:voltar",
            gravador::Pedido::Fechar => "janela:sair",
        };
        let _ = envio.lock().unwrap().send_event(m.into());
    });

    let mut aberta: Option<Janela> = None;
    // Fechar passa pela tela, que avisa se há um corte por exportar. Um segundo pedido no X fecha direto,
    // para a janela nunca ficar presa se a tela não responder.
    let mut fechando = false;
    let mut saindo = false;
    laco.run(move |evento, alvo, controle| {
        *controle = ControlFlow::Wait;
        let mut fechar = false;
        match evento {
            Event::NewEvents(StartCause::Init) if !escondido => {
                let _ = app.envio.lock().unwrap().send_event("janela:voltar".into());
            }
            Event::UserEvent(m) if m == "janela:voltar" => {
                let pedido = unica::pedido(&pasta_dados());
                match &aberta {
                    Some(a) => {
                        if !unica::trazer(a.janela.hwnd() as isize) {
                            a.janela.set_focus();
                        }
                        if let Some(p) = pedido {
                            let id = app.registrar(p);
                            app.mandar(json!({"tipo": "externo", "id": id}));
                        }
                    }
                    None => {
                        if pedido.is_some() {
                            *app.abrir.lock().unwrap() = pedido;
                        }
                        (fechando, saindo) = (false, false);
                        match abrir_janela(&app, alvo) {
                            Ok(a) => {
                                app.janela.store(a.janela.hwnd() as isize, Ordering::Relaxed);
                                aberta = Some(a);
                                gravador::aparar_janela(8);
                            }
                            Err(e) => {
                                unica::dizer(&format!("Não consegui abrir a janela do AfterClutch.\n\n{e}"));
                                fechar = true;
                            }
                        }
                    }
                }
            }
            Event::UserEvent(m) if m == "janela:sair" => {
                saindo = true;
                match &aberta {
                    // Sempre passa pela pergunta, mesmo repetido.
                    Some(a) => {
                        let _ = a.tela.evaluate_script("fechar()");
                    }
                    None => fechar = true,
                }
            }
            Event::UserEvent(m) if m == "janela:ficar" => (fechando, saindo) = (false, false),
            Event::UserEvent(m) if m == "janela:instalar" => {
                let pronto = app.instalador.lock().unwrap().take();
                if pronto.is_some_and(|p| atualizar::instalar(&p).is_ok()) {
                    (fechar, saindo) = (true, true);
                } else {
                    app.mandar(json!({"tipo": "baixou", "erro": true}));
                }
            }
            Event::UserEvent(m) if m == "janela:fechar" => fechar = true,
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => match &aberta {
                Some(a) if !fechando => {
                    fechando = true;
                    let _ = a.tela.evaluate_script("fechar()");
                }
                _ => fechar = true,
            },
            Event::UserEvent(m) => {
                if let Some(a) = &aberta {
                    match m.strip_prefix("janela:") {
                        Some(acao) => mover_janela(&a.janela, acao),
                        None => {
                            let _ = a.tela.evaluate_script(&format!("receber({m})"));
                        }
                    }
                }
            }
            // Fora de uso, a janela devolve a memória que não está usando. O que fizer falta volta sozinho.
            Event::WindowEvent { event: WindowEvent::Focused(false), .. } => gravador::aparar_janela(3),
            Event::WindowEvent { event: WindowEvent::Resized(_), .. } => {
                if let Some(a) = &aberta {
                    let _ = a.tela.evaluate_script(&format!("window.maximizada?.({})", a.janela.is_maximized()));
                    let nivel = if a.janela.is_minimized() { MemoryUsageLevel::Low } else { MemoryUsageLevel::Normal };
                    let _ = a.tela.set_memory_usage_level(nivel);
                }
            }
            _ => {}
        }
        if fechar {
            app.ctl.cancelar();
            gravador::parar_teste_da_live();
            app.janela.store(0, Ordering::Relaxed);
            aberta = None;
            if saindo || !(gravador::ligado() || gravador::ao_vivo() || gravador::gravando()) {
                gravador::encerrar();
                *controle = ControlFlow::Exit;
            } else {
                gravador::devolver_memoria();
                gravador::avisar_que_continua();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::tapa;

    #[test]
    fn janela_tapada_so_por_inteiro() {
        let nossa = [300, 100, 1600, 900];
        assert!(tapa([-8, -8, 1928, 1088], nossa)); // maximizada
        assert!(tapa([0, 0, 1920, 1080], [-8, -8, 1928, 1040])); // jogo em tela cheia sobre a nossa maximizada
        assert!(!tapa([0, 0, 1500, 1080], nossa)); // sobra um pedaço
        assert!(!tapa([1920, 0, 3840, 1080], nossa)); // outro monitor
    }
}
