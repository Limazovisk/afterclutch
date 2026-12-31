//! Ponte pequena entre os trechos do bufferless e a biblioteca padrão.

use windows::Win32::Foundation::E_FAIL;

pub use std::sync::OnceLock;
pub type Result<T> = windows::core::Result<T>;

pub fn error(m: &str) -> windows::core::Error {
    windows::core::Error::new(E_FAIL, m)
}

#[derive(Default)]
pub struct Mutex<T>(std::sync::Mutex<T>);

impl<T> Mutex<T> {
    pub const fn new(v: T) -> Self {
        Self(std::sync::Mutex::new(v))
    }
    pub fn lock(&self) -> std::sync::MutexGuard<'_, T> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub mod thread {
    pub fn sleep_ms(ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

pub mod path {
    pub fn file_name(p: &str) -> &str {
        p.rsplit(['\\', '/']).next().unwrap_or(p)
    }
    pub fn file_stem(p: &str) -> &str {
        let n = file_name(p);
        n.rsplit_once('.').map_or(n, |(a, _)| a)
    }
}

pub mod fs {
    use std::io::Write;
    pub use std::fs::File;

    pub struct BufWriter(std::io::BufWriter<File>);

    impl BufWriter {
        pub fn new(f: File, tamanho: usize) -> Self {
            Self(std::io::BufWriter::with_capacity(tamanho, f))
        }
        pub fn write_all(&mut self, b: &[u8]) -> super::Result<()> {
            Ok(self.0.write_all(b)?)
        }
        pub fn flush(&mut self) -> super::Result<()> {
            Ok(self.0.flush()?)
        }
    }
}