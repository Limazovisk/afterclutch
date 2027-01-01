//! Onde ficam os últimos segundos já comprimidos: em arquivos temporários de 16 MB, para não ocupar
//! memória durante o jogo. Só o pedaço mais novo espera em memória até ser gravado, em outra linha
//! de execução: um disco lento não atrasa a captura. Um arquivo some quando ninguém mais usa o que
//! há nele, e o Windows o apaga mesmo se o programa cair. Se o disco falhar, tudo fica na memória.

use crate::rt::{Mutex, Result};
use std::fs::{File, OpenOptions};
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Sender, channel};

const TRECHO: u64 = 16 << 20;
/// Sem pasta, pedaços pequenos: a memória de um só volta quando tudo o que há nele foi usado.
const TRECHO_NA_MEMORIA: u64 = 1 << 20;
const BLOCO: usize = 512 << 10;

/// O disco recusou alguma coisa: o que chega está ficando na memória.
pub static FALHOU: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct Estado {
    /// Bytes já no disco. Depois deles vêm `indo` e, por último, `ram`.
    gravado: u64,
    indo: Arc<Vec<u8>>,
    ram: Vec<u8>,
    na_fila: bool,
    completo: bool,
    falhou: bool,
}

#[derive(Default)]
pub struct Trecho {
    arquivo: Option<File>,
    e: Mutex<Estado>,
}

impl Trecho {
    fn novo(pasta: Option<&Path>) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        const APAGAR_AO_FECHAR: u32 = 0x0400_0000;
        let arquivo = pasta.and_then(|p| {
            let nome = format!("{}-{}.tmp", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
            let r = OpenOptions::new().read(true).write(true).create_new(true).custom_flags(APAGAR_AO_FECHAR).open(p.join(nome));
            r.inspect_err(|e| {
                log!("disco: {e}; guardando na memoria");
                FALHOU.store(true, Ordering::Relaxed);
            })
            .ok()
        });
        Self { arquivo, ..Default::default() }
    }

    /// Posição do que entrou e se há um bloco pronto para o disco.
    fn por(&self, dados: &[u8]) -> (u64, bool) {
        let mut e = self.e.lock();
        let pos = e.gravado + (e.indo.len() + e.ram.len()) as u64;
        e.ram.extend_from_slice(dados);
        let pronto = e.ram.len() >= BLOCO;
        (pos, self.enfileirar(&mut e, pronto))
    }

    fn completar(&self) -> bool {
        let mut e = self.e.lock();
        e.completo = true;
        let sobra = !e.ram.is_empty();
        self.enfileirar(&mut e, sobra)
    }

    fn enfileirar(&self, e: &mut Estado, pronto: bool) -> bool {
        let vai = pronto && self.arquivo.is_some() && !e.na_fila && !e.falhou;
        e.na_fila |= vai;
        vai
    }

    /// Roda na linha que grava. Quem lê enquanto isso encontra os dados em `indo`.
    fn escoar(&self) {
        let Some(arquivo) = &self.arquivo else { return };
        loop {
            let (indo, mut pos) = {
                let mut e = self.e.lock();
                if e.ram.is_empty() || (e.ram.len() < BLOCO && !e.completo) {
                    e.na_fila = false;
                    return;
                }
                let nova = Vec::with_capacity(if e.completo { 0 } else { BLOCO + BLOCO / 4 });
                e.indo = Arc::new(std::mem::replace(&mut e.ram, nova));
                (e.indo.clone(), e.gravado)
            };
            let mut resto = &indo[..];
            while !resto.is_empty() {
                match arquivo.seek_write(resto, pos) {
                    Ok(n) if n > 0 => {
                        resto = &resto[n..];
                        pos += n as u64;
                    }
                    r => {
                        log!("disco: {r:?}; este trecho fica na memoria");
                        self.e.lock().falhou = true;
                        FALHOU.store(true, Ordering::Relaxed);
                        return;
                    }
                }
            }
            let mut e = self.e.lock();
            e.gravado = pos;
            e.indo = Arc::default();
        }
    }

    fn ler(&self, pos: u64, tamanho: usize) -> Result<Vec<u8>> {
        {
            let e = self.e.lock();
            if pos >= e.gravado {
                let i = (pos - e.gravado) as usize;
                let (de, i) = if i < e.indo.len() { (&e.indo[..], i) } else { (&e.ram[..], i - e.indo.len()) };
                return Ok(de[i..i + tamanho].to_vec());
            }
        }
        let mut b = vec![0; tamanho];
        let mut lido = 0;
        while lido < tamanho {
            match self.arquivo.as_ref().unwrap().seek_read(&mut b[lido..], pos + lido as u64)? {
                0 => return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into()),
                n => lido += n,
            }
        }
        Ok(b)
    }
}

/// Um pacote guardado. Copiar é barato: os dados continuam onde estão.
#[derive(Clone)]
pub struct Guardado {
    pub pts: i64,
    pub key: bool,
    pub tamanho: u32,
    /// Tamanho dentro do MP4, calculado na chegada para não reler tudo ao salvar.
    pub no_mp4: u32,
    /// Em 32 bits: com meia hora, são centenas de milhares destes na memória.
    pos: u32,
    trecho: Arc<Trecho>,
}

impl Guardado {
    /// É o mesmo pacote, e não só um igual?
    pub fn mesmo(&self, o: &Self) -> bool {
        self.pos == o.pos && Arc::ptr_eq(&self.trecho, &o.trecho)
    }

    pub fn ler(&self) -> Result<Vec<u8>> {
        self.trecho.ler(self.pos as u64, self.tamanho as usize)
    }
}

/// Sem pasta, guarda tudo na memória.
#[derive(Default)]
pub struct Deposito {
    pasta: Option<PathBuf>,
    atual: Option<Arc<Trecho>>,
    usado: u64,
    fila: Option<Sender<Arc<Trecho>>>,
}

impl Deposito {
    pub fn em(pasta: PathBuf) -> Self {
        // Restos de uma queda de energia.
        for f in std::fs::read_dir(&pasta).into_iter().flatten().flatten() {
            if f.path().extension().is_some_and(|x| x == "tmp") {
                let _ = std::fs::remove_file(f.path());
            }
        }
        let _ = std::fs::create_dir_all(&pasta);
        Self { pasta: Some(pasta), ..Default::default() }
    }

    pub fn guardar(&mut self, pts: i64, key: bool, dados: &[u8], no_mp4: u32) -> Guardado {
        if self.usado >= if self.pasta.is_some() { TRECHO } else { TRECHO_NA_MEMORIA } {
            if let Some(t) = self.atual.take() {
                if t.completar() {
                    self.mandar(t);
                }
            }
        }
        let trecho = match &self.atual {
            Some(t) => t.clone(),
            None => {
                self.usado = 0;
                self.atual.insert(Arc::new(Trecho::novo(self.pasta.as_deref()))).clone()
            }
        };
        let (pos, gravar) = trecho.por(dados);
        self.usado = pos + dados.len() as u64;
        if gravar {
            self.mandar(trecho.clone());
        }
        Guardado { pts, key, tamanho: dados.len() as u32, no_mp4, pos: pos as u32, trecho }
    }

    /// Esquece o trecho em uso e encerra a linha que grava.
    pub fn soltar(&mut self) {
        self.atual = None;
        self.fila = None;
        FALHOU.store(false, Ordering::Relaxed);
    }

    fn mandar(&mut self, t: Arc<Trecho>) {
        let fila = self.fila.get_or_insert_with(|| {
            let (envia, recebe) = channel::<Arc<Trecho>>();
            std::thread::spawn(move || {
                for t in recebe {
                    t.escoar();
                }
            });
            envia
        });
        let _ = fila.send(t);
    }
}

#[cfg(test)]
mod testes {
    use super::*;

    fn dados(i: u32) -> Vec<u8> {
        (0..20_000 + i % 977).map(|k| (k * 31 + i * 7) as u8).collect()
    }

    #[test]
    fn devolve_igual_da_memoria_e_do_disco_e_apaga_no_fim() {
        let pasta = std::env::temp_dir().join(format!("afterclutch-deposito-{}", std::process::id()));
        let mut d = Deposito::em(pasta.clone());
        let g: Vec<_> = (0..2000).map(|i| d.guardar(i as i64, false, &dados(i), 0)).collect();
        // Lendo com a gravação ainda em andamento.
        for (i, p) in g.iter().enumerate() {
            assert!(p.ler().unwrap() == dados(i as u32), "pacote {i}");
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
        let na_memoria: usize = [&g[0], &g[900], &g[1999]].iter().map(|p| p.trecho.e.lock().ram.len()).sum();
        assert!(na_memoria < 2 * BLOCO, "{na_memoria}");
        assert!(g[0].trecho.e.lock().gravado >= TRECHO);
        for (i, p) in g.iter().enumerate() {
            assert!(p.ler().unwrap() == dados(i as u32), "pacote {i} no disco");
        }
        assert_eq!(std::fs::read_dir(&pasta).unwrap().count(), 3);
        drop(g);
        d.soltar();
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(std::fs::read_dir(&pasta).unwrap().count(), 0);
        std::fs::remove_dir(&pasta).unwrap();
    }

    #[test]
    fn sem_disco_guarda_na_memoria() {
        let mut d = Deposito { pasta: Some("Z:/nao/existe".into()), ..Default::default() };
        let g: Vec<_> = (0..1000).map(|i| d.guardar(0, false, &dados(i), 0)).collect();
        assert!(g.iter().enumerate().all(|(i, p)| p.ler().unwrap() == dados(i as u32)));
    }
}
