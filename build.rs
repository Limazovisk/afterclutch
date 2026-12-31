//! Grava o ícone dentro do .exe, para o Windows mostrar o mesmo na pasta, no atalho e na barra.
//! Monta o arquivo de recursos à mão para não depender de outra ferramenta.
use std::{env, fs, path::PathBuf};

fn recurso(res: &mut Vec<u8>, tipo: u16, nome: u16, dados: &[u8]) {
    res.extend((dados.len() as u32).to_le_bytes());
    res.extend(32u32.to_le_bytes());
    for x in [0xFFFF, tipo, 0xFFFF, nome, 0, 0, 0x1010, 0, 0, 0, 0, 0] {
        res.extend(x.to_le_bytes());
    }
    res.extend(dados);
    res.resize(res.len().next_multiple_of(4), 0);
}

/// Um bloco da ficha do programa (VS_VERSIONINFO): tamanho, cabeçalho, nome, valor e filhos.
fn bloco(nome: &str, valor: &[u8], texto: bool, filhos: &[Vec<u8>]) -> Vec<u8> {
    let larga = |t: &str| t.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
    let conta = if texto { valor.len() / 2 } else { valor.len() } as u16;
    let mut b = vec![0, 0];
    b.extend(conta.to_le_bytes());
    b.extend((texto as u16).to_le_bytes());
    b.extend(larga(nome));
    b.resize(b.len().next_multiple_of(4), 0);
    b.extend(valor);
    for f in filhos {
        b.resize(b.len().next_multiple_of(4), 0);
        b.extend(f);
    }
    let n = b.len() as u16;
    b[..2].copy_from_slice(&n.to_le_bytes());
    b
}

/// Nome e versão que o Gerenciador de Tarefas e as propriedades do arquivo mostram.
fn versao() -> Vec<u8> {
    let v = env::var("CARGO_PKG_VERSION").unwrap();
    let n: Vec<u32> = v.split('.').map(|x| x.parse().unwrap()).collect();
    let (alto, baixo) = (n[0] << 16 | n[1], n[2] << 16);
    let fixo: Vec<u8> = [0xFEEF04BD, 0x10000, alto, baixo, alto, baixo, 0x3F, 0, 0x40004, 1, 0, 0, 0].iter().flat_map(|x: &u32| x.to_le_bytes()).collect();
    let linha = |k: &str, t: &str| bloco(k, &t.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect::<Vec<u8>>(), true, &[]);
    let linhas = [linha("FileDescription", "AfterClutch"), linha("ProductName", "AfterClutch"), linha("OriginalFilename", "AfterClutch.exe"), linha("FileVersion", &v), linha("ProductVersion", &v)];
    // 0416 = português do Brasil; 04B0 (1200) = Unicode.
    let textos = bloco("StringFileInfo", &[], true, &[bloco("041604B0", &[], true, &linhas)]);
    let lingua = bloco("VarFileInfo", &[], true, &[bloco("Translation", &[0x16, 4, 0xB0, 4], false, &[])]);
    bloco("VS_VERSION_INFO", &fixo, false, &[textos, lingua])
}

fn main() {
    let aqui = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let ico = aqui.ancestors().take(2).map(|p| p.join("ui").join("icone.ico")).find(|p| p.exists()).unwrap();
    println!("cargo:rerun-if-changed={}", ico.display());
    let b = fs::read(ico).unwrap();
    let n = u16::from_le_bytes([b[4], b[5]]);
    // Todo .res começa com um recurso vazio.
    let mut res = vec![0, 0, 0, 0, 32, 0, 0, 0, 0xFF, 0xFF, 0, 0, 0xFF, 0xFF, 0, 0];
    res.resize(32, 0);
    let mut grupo = b[..6].to_vec();
    for i in 0..n {
        let e = &b[6 + i as usize * 16..][..16];
        let num = |k: usize| u32::from_le_bytes(e[k..k + 4].try_into().unwrap()) as usize;
        recurso(&mut res, 3, i + 1, &b[num(12)..num(12) + num(8)]);
        grupo.extend(&e[..12]);
        grupo.extend((i + 1).to_le_bytes());
    }
    recurso(&mut res, 14, 1, &grupo);
    recurso(&mut res, 16, 1, &versao());
    let saida = PathBuf::from(env::var("OUT_DIR").unwrap()).join("icone.res");
    fs::write(&saida, res).unwrap();
    println!("cargo:rustc-link-arg-bins={}", saida.display());
}
