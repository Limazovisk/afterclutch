//! Conexão criptografada pelo próprio Windows (SChannel), que também confere o certificado do servidor.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use windows::Win32::Foundation::*;
use windows::Win32::Security::Authentication::Identity::*;
use windows::Win32::Security::Credentials::SecHandle;

const PEDIDOS: ISC_REQ_FLAGS =
    ISC_REQ_FLAGS(ISC_REQ_SEQUENCE_DETECT.0 | ISC_REQ_REPLAY_DETECT.0 | ISC_REQ_CONFIDENTIALITY.0 | ISC_REQ_ALLOCATE_MEMORY.0 | ISC_REQ_STREAM.0);

pub struct Tls {
    tcp: TcpStream,
    cred: SecHandle,
    ctx: Option<SecHandle>,
    servidor: Vec<u16>,
    tamanhos: SecPkgContext_StreamSizes,
    /// Chegou da rede e ainda não foi decifrado.
    cifrado: Vec<u8>,
    claro: Vec<u8>,
}

fn pedaco(tipo: u32, b: &mut [u8]) -> SecBuffer {
    SecBuffer { cbBuffer: b.len() as u32, BufferType: tipo, pvBuffer: if b.is_empty() { std::ptr::null_mut() } else { b.as_mut_ptr() as _ } }
}

fn lista(b: &mut [SecBuffer]) -> SecBufferDesc {
    SecBufferDesc { ulVersion: SECBUFFER_VERSION, cBuffers: b.len() as u32, pBuffers: b.as_mut_ptr() }
}

fn erro(r: windows::core::HRESULT) -> io::Error {
    io::Error::other(format!("conexao segura: {}", r.message()))
}

impl Tls {
    /// `conferir` falso só existe para o servidor local dos testes.
    pub fn novo(tcp: TcpStream, servidor: &str, conferir: bool) -> io::Result<Self> {
        let conferir = conferir || !cfg!(debug_assertions);
        let dados = SCH_CREDENTIALS {
            dwVersion: SCH_CREDENTIALS_VERSION,
            dwFlags: (SCH_CRED_NO_DEFAULT_CREDS | SCH_USE_STRONG_CRYPTO | if conferir { SCH_CRED_AUTO_CRED_VALIDATION } else { SCH_CRED_MANUAL_CRED_VALIDATION }).0,
            ..Default::default()
        };
        let mut cred = SecHandle::default();
        unsafe {
            AcquireCredentialsHandleW(None, UNISP_NAME_W, SECPKG_CRED_OUTBOUND, None, Some(&dados as *const _ as _), None, None, &mut cred, None)
                .map_err(io::Error::other)?;
        }
        let mut t = Self {
            tcp,
            cred,
            ctx: None,
            servidor: servidor.encode_utf16().chain([0]).collect(),
            tamanhos: Default::default(),
            cifrado: Vec::new(),
            claro: Vec::new(),
        };
        t.negociar()?;
        unsafe { QueryContextAttributesW(&t.ctx.unwrap(), SECPKG_ATTR_STREAM_SIZES, &mut t.tamanhos as *mut _ as _).map_err(io::Error::other)? };
        Ok(t)
    }

    fn chegou(&mut self) -> io::Result<usize> {
        let mut b = [0u8; 16384];
        let n = self.tcp.read(&mut b)?;
        self.cifrado.extend_from_slice(&b[..n]);
        Ok(n)
    }

    fn mais(&mut self) -> io::Result<()> {
        if self.chegou()? == 0 { Err(io::ErrorKind::UnexpectedEof.into()) } else { Ok(()) }
    }

    /// O acordo das chaves, no começo e quando o servidor as renova.
    fn negociar(&mut self) -> io::Result<()> {
        loop {
            let mut entrada = [pedaco(SECBUFFER_TOKEN, &mut self.cifrado), pedaco(SECBUFFER_EMPTY, &mut [])];
            let entra = lista(&mut entrada);
            let mut saida = [pedaco(SECBUFFER_TOKEN, &mut [])];
            let mut sai = lista(&mut saida);
            let (mut novo, mut atributos) = (self.ctx.unwrap_or_default(), 0u32);
            let r = unsafe {
                InitializeSecurityContextW(
                    Some(&self.cred), self.ctx.as_ref().map(|c| c as *const _), Some(self.servidor.as_ptr()), PEDIDOS, 0, 0,
                    self.ctx.is_some().then_some(&entra as *const _), 0, Some(&mut novo), Some(&mut sai), &mut atributos, None,
                )
            };
            if r == SEC_E_INCOMPLETE_MESSAGE {
                self.mais()?;
                continue;
            }
            if r.is_ok() {
                self.ctx = Some(novo);
            }
            if !saida[0].pvBuffer.is_null() {
                let b = unsafe { std::slice::from_raw_parts(saida[0].pvBuffer as *const u8, saida[0].cbBuffer as usize) };
                let envio = self.tcp.write_all(b);
                unsafe {
                    let _ = FreeContextBuffer(saida[0].pvBuffer);
                }
                envio?;
            }
            if r == SEC_I_INCOMPLETE_CREDENTIALS {
                continue;
            }
            if r.is_err() {
                return Err(erro(r));
            }
            let sobra = if entrada[1].BufferType == SECBUFFER_EXTRA { entrada[1].cbBuffer as usize } else { 0 };
            self.cifrado.drain(..self.cifrado.len() - sobra);
            if r == SEC_E_OK {
                return Ok(());
            }
            if self.cifrado.is_empty() {
                self.mais()?;
            }
        }
    }
}

impl Read for Tls {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        loop {
            if !self.claro.is_empty() {
                let n = b.len().min(self.claro.len());
                b[..n].copy_from_slice(&self.claro[..n]);
                self.claro.drain(..n);
                return Ok(n);
            }
            if !self.cifrado.is_empty() {
                let mut p = [pedaco(SECBUFFER_DATA, &mut self.cifrado), pedaco(0, &mut []), pedaco(0, &mut []), pedaco(0, &mut [])];
                let d = lista(&mut p);
                let r = unsafe { DecryptMessage(&self.ctx.unwrap(), &d, 0, None) };
                if r == SEC_I_CONTEXT_EXPIRED {
                    return Ok(0);
                }
                if r != SEC_E_INCOMPLETE_MESSAGE {
                    if r.is_err() {
                        return Err(erro(r));
                    }
                    let mut sobra = 0;
                    for x in &p {
                        match x.BufferType {
                            SECBUFFER_DATA if x.cbBuffer > 0 => {
                                self.claro.extend_from_slice(unsafe { std::slice::from_raw_parts(x.pvBuffer as *const u8, x.cbBuffer as usize) })
                            }
                            SECBUFFER_EXTRA => sobra = x.cbBuffer as usize,
                            _ => {}
                        }
                    }
                    self.cifrado.drain(..self.cifrado.len() - sobra);
                    if r == SEC_I_RENEGOTIATE {
                        self.negociar()?;
                    }
                    continue;
                }
            }
            if self.chegou()? == 0 {
                return Ok(0);
            }
        }
    }
}

impl Write for Tls {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let (antes, depois) = (self.tamanhos.cbHeader as usize, self.tamanhos.cbTrailer as usize);
        let mut tudo = Vec::with_capacity(b.len() + (antes + depois) * (b.len() / 16000 + 1));
        for parte in b.chunks(self.tamanhos.cbMaximumMessage as usize) {
            let mut m = vec![0u8; antes + parte.len() + depois];
            m[antes..antes + parte.len()].copy_from_slice(parte);
            let (h, resto) = m.split_at_mut(antes);
            let (corpo, fim) = resto.split_at_mut(parte.len());
            let mut p = [pedaco(SECBUFFER_STREAM_HEADER, h), pedaco(SECBUFFER_DATA, corpo), pedaco(SECBUFFER_STREAM_TRAILER, fim), pedaco(0, &mut [])];
            let d = lista(&mut p);
            let r = unsafe { EncryptMessage(&self.ctx.unwrap(), 0, &d, 0) };
            if r.is_err() {
                return Err(erro(r));
            }
            let n = (p[0].cbBuffer + p[1].cbBuffer + p[2].cbBuffer) as usize;
            tudo.extend_from_slice(&m[..n]);
        }
        self.tcp.write_all(&tudo)?;
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Tls {
    fn drop(&mut self) {
        unsafe {
            if let Some(c) = &self.ctx {
                let _ = DeleteSecurityContext(c);
            }
            let _ = FreeCredentialsHandle(&self.cred);
        }
    }
}

#[cfg(test)]
mod testes {
    use super::*;

    /// Com `CORTA_TLS=<porta>`: um servidor local de certificado próprio, que ninguém reconhece.
    #[test]
    #[ignore]
    fn recusa_certificado_desconhecido() {
        let porta: u16 = std::env::var("CORTA_TLS").unwrap().parse().unwrap();
        let ligar = || TcpStream::connect(("127.0.0.1", porta)).unwrap();
        assert!(Tls::novo(ligar(), "127.0.0.1", true).is_err());
        assert!(Tls::novo(ligar(), "127.0.0.1", false).is_ok());
    }
}
