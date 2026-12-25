//! Hipervínculos OSC 8 y codificación de direcciones.
//!
//! Cada resultado puede llevar a la derecha un enlace que, según el modo:
//! - `bfind://reveal?path=<ruta codificada>` → invoca `bfind reveal`, que abre el
//!   explorador de archivos con el elemento seleccionado (requiere
//!   `bfind install-protocol`).
//! - `file:///carpeta_padre/` → abre la carpeta contenedora (siempre disponible).
//!
//! Los enlaces solo se emiten cuando la salida es un terminal (nunca en tuberías).

use std::path::Path;

use anyhow::{Context, Result};
use clap::ValueEnum;

use crate::index::data_dir;

/// Modo de generación de enlaces (`--links`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum LinkMode {
    /// `bfind://` si el protocolo está registrado; si no, `file:///`.
    #[default]
    Auto,
    /// Siempre `bfind://`.
    Protocol,
    /// Siempre `file:///`.
    File,
    /// Sin enlaces (`--no-links`).
    Off,
}

/// Destino efectivo de un enlace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkTarget {
    /// `bfind://reveal?path=...`
    Protocol,
    /// `file:///carpeta_padre/`
    File,
}

impl LinkTarget {
    /// Texto visible del enlace.
    pub fn label(self) -> &'static str {
        match self {
            Self::Protocol => "↗ revelar",
            Self::File => "↗ carpeta",
        }
    }
}

impl LinkMode {
    /// Resuelve el modo sabiendo si la salida es un terminal. Sin TTY nunca se
    /// emiten enlaces, para que la salida redirigida sea texto limpio.
    pub fn resolve(self, is_tty: bool) -> Option<LinkTarget> {
        if !is_tty {
            return None;
        }
        match self {
            Self::Off => None,
            Self::Protocol => Some(LinkTarget::Protocol),
            Self::File => Some(LinkTarget::File),
            Self::Auto => Some(if protocol_installed() {
                LinkTarget::Protocol
            } else {
                LinkTarget::File
            }),
        }
    }
}

/// Archivo marcador que `bfind install-protocol` deja creado.
pub fn marker_path() -> Result<std::path::PathBuf> {
    Ok(data_dir()?.join("protocol.installed"))
}

/// `true` si el protocolo `bfind://` se registró en este equipo.
pub fn protocol_installed() -> bool {
    marker_path().map(|marker| marker.exists()).unwrap_or(false)
}

/// Codifica por ciento `text`, dejando intactos los caracteres no reservados
/// (`A-Za-z0-9-._~`) y los indicados en `keep`.
pub fn percent_encode(text: &str, keep: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        let ch = byte as char;
        if byte.is_ascii_alphanumeric() || matches!(ch, '-' | '.' | '_' | '~') || keep.contains(ch)
        {
            out.push(ch);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Decodifica por ciento un componente de URL. Rechaza secuencias `%` incompletas
/// y resultados que no sean UTF-8 válido.
pub fn percent_decode(text: &str) -> Result<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes
                .get(i + 1..i + 3)
                .context("secuencia % incompleta en la URL")?;
            let value = u8::from_str_radix(std::str::from_utf8(hex)?, 16)
                .context("secuencia % inválida en la URL")?;
            out.push(value);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).context("la URL contiene bytes que no son UTF-8 válido")
}

/// `file:///` de una ruta existente. Con `trailing_slash` se refiere a una carpeta.
pub fn file_url(path: &Path, trailing_slash: bool) -> String {
    let mut text = path.to_string_lossy().replace('\\', "/");
    if let Some(drive) = text.strip_prefix(|c: char| c.is_ascii_alphabetic()) {
        // "C:/Users" → "/C:/Users" (autoridad vacía + ruta absoluta).
        if drive.starts_with(':') {
            text.insert(0, '/');
        }
    }
    let mut url = format!("file://{}", percent_encode(&text, "/:"));
    if trailing_slash && !url.ends_with('/') {
        url.push('/');
    }
    url
}

/// `bfind://reveal?path=<ruta codificada>` de una ruta.
pub fn reveal_url(path: &Path) -> String {
    format!(
        "bfind://reveal?path={}",
        percent_encode(&path.to_string_lossy(), "")
    )
}

/// Secuencia OSC 8 que convierte `text` en un hipervínculo a `url`.
pub fn osc8(url: &str, text: &str) -> String {
    format!("\x1b]8;;{url}\x1b\\{text}\x1b]8;;\x1b\\")
}

/// URL y etiqueta del enlace para un resultado.
pub fn link_for(path: &Path, target: LinkTarget) -> (String, &'static str) {
    match target {
        LinkTarget::Protocol => (reveal_url(path), target.label()),
        LinkTarget::File => {
            let parent = path.parent().unwrap_or(path);
            (file_url(parent, true), target.label())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn codifica_y_decodifica_rutas() {
        let path = PathBuf::from("/tmp/mi carpeta/diseño ñ.rs");
        let url = reveal_url(&path);
        assert!(url.starts_with("bfind://reveal?path="));
        assert!(!url.contains(' '), "los espacios deben ir codificados");
        let decoded = percent_decode(url.split("path=").nth(1).unwrap()).unwrap();
        assert_eq!(PathBuf::from(decoded), path);
    }

    #[test]
    fn rechaza_codificaciones_invalidas() {
        assert!(percent_decode("%zz").is_err());
        assert!(percent_decode("%4").is_err());
        assert!(percent_decode("%FF").is_err());
    }

    #[test]
    fn urls_file_con_carpetas() {
        assert_eq!(
            file_url(Path::new("/home/ana/docs"), true),
            "file:///home/ana/docs/"
        );
        #[cfg(windows)]
        assert_eq!(
            file_url(Path::new(r"C:\Users\ana mis docs"), true),
            "file:///C:/Users/ana%20mis%20docs/"
        );
    }

    #[test]
    fn osc8_con_acentos_espacios_y_especiales() {
        let path = PathBuf::from("/tmp/mi carpeta/niño #1 & 100%;ok.txt");
        let url = reveal_url(&path);
        assert!(url.starts_with("bfind://reveal?path="));
        assert!(!url.contains(' '));
        assert!(!url.contains('#'));
        assert!(!url.contains('&'));
        assert!(!url.contains(';'));
        let wrapped = osc8(&url, "↗ revelar");
        assert!(wrapped.starts_with("\x1b]8;;bfind://reveal?path="));
        assert!(wrapped.ends_with("\x1b\\↗ revelar\x1b]8;;\x1b\\"));
    }
}
