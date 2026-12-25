//! Huella «semántica» de contenedores ZIP (EPUB, CBZ, ZIP) para `bfind dup`.
//!
//! Dos libros EPUB con el mismo contenido pueden diferir en algunos bytes porque
//! ciertos lectores escriben dentro del propio archivo al abrirlo (p. ej. el visor
//! de Calibre guarda la última posición de lectura en
//! `META-INF/calibre_bookmarks.txt`), o porque se volvieron a comprimir con otras
//! fechas u otro nivel de compresión.
//!
//! En lugar de comparar los bytes del archivo, aquí se lee solo el **directorio
//! central** del ZIP (al final del archivo, normalmente unos pocos KiB) y se calcula
//! una huella BLAKE3 de la lista ordenada de entradas `(nombre, CRC-32, tamaño sin
//! comprimir)`. No se descomprime nada. Se descartan:
//!
//! - las carpetas (entradas terminadas en `/`), que no tienen contenido;
//! - las entradas volátiles de [`VOLATILE_ENTRIES`], que cambian solas al leer.
//!
//! Se ignoran así las fechas internas, el método y nivel de compresión, el orden
//! de las entradas y los comentarios del ZIP. Si el archivo no es un ZIP válido
//! (o usa variantes poco habituales, como ZIP multivolumen) la función devuelve
//! `None` y el archivo se compara solo byte a byte.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// Extensiones (sin punto, sin distinguir mayúsculas) que se comparan por contenido interno.
pub const EXTENSIONS: &[&str] = &["epub", "cbz", "zip"];

/// Entradas internas que los lectores modifican por sí solos y que no forman
/// parte del contenido. Comparación exacta de la ruta, sin distinguir mayúsculas.
pub const VOLATILE_ENTRIES: &[&str] = &[
    // Visor de Calibre: última posición de lectura y marcadores.
    "META-INF/calibre_bookmarks.txt",
];

/// Prefijo de dominio de la huella; cambiarlo invalida huellas anteriores.
const DOMAIN: &[u8] = b"bfind-zip-v1\0";

/// Límite de tamaño del directorio central que se acepta leer (protección frente
/// a archivos corruptos o malintencionados).
const MAX_CENTRAL_DIR: u64 = 64 * 1024 * 1024;

const EOCD_SIG: u32 = 0x0605_4b50;
const EOCD_LEN: usize = 22;
const MAX_COMMENT: usize = 0xFFFF;
const EOCD64_LOCATOR_SIG: u32 = 0x0706_4b50;
const EOCD64_LOCATOR_LEN: u64 = 20;
const EOCD64_SIG: u32 = 0x0606_4b50;
const EOCD64_LEN: usize = 56;
const CENTRAL_HEADER_SIG: u32 = 0x0201_4b50;
const CENTRAL_HEADER_LEN: usize = 46;
const ZIP64_EXTRA_ID: u16 = 0x0001;

/// `true` si la extensión del archivo indica un contenedor ZIP comparable por contenido.
pub fn is_candidate(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| EXTENSIONS.iter().any(|c| ext.eq_ignore_ascii_case(c)))
}

/// `true` si la entrada interna es volátil (ver [`VOLATILE_ENTRIES`]).
pub fn is_volatile(name: &str) -> bool {
    VOLATILE_ENTRIES
        .iter()
        .any(|volatile| name.eq_ignore_ascii_case(volatile))
}

/// Una entrada del directorio central, con los datos que determinan su contenido.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ZipEntry {
    name: Vec<u8>,
    crc: u32,
    size: u64,
}

/// Huella del contenido interno del ZIP. `Ok(None)` si no es un ZIP reconocible o
/// no tiene ninguna entrada con contenido; `Err` solo ante errores de lectura.
pub fn fingerprint(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    Ok(read_central_directory(&mut file, len)?.and_then(fingerprint_entries))
}

/// Huella de una lista de entradas: se filtran carpetas y volátiles, se ordenan por
/// nombre y se codifican de forma inequívoca (longitud + bytes).
fn fingerprint_entries(mut entries: Vec<ZipEntry>) -> Option<Vec<u8>> {
    entries.retain(|entry| {
        !entry.name.ends_with(b"/")
            && !std::str::from_utf8(&entry.name).is_ok_and(is_volatile)
    });
    if entries.is_empty() {
        return None;
    }
    entries.sort();
    let mut hasher = blake3::Hasher::new();
    hasher.update(DOMAIN);
    for entry in &entries {
        hasher.update(&(entry.name.len() as u64).to_le_bytes());
        hasher.update(&entry.name);
        hasher.update(&entry.crc.to_le_bytes());
        hasher.update(&entry.size.to_le_bytes());
    }
    Some(hasher.finalize().as_bytes().to_vec())
}

/// Lee y analiza el directorio central. `Ok(None)` si la estructura no es válida.
fn read_central_directory(file: &mut File, len: u64) -> io::Result<Option<Vec<ZipEntry>>> {
    if len < EOCD_LEN as u64 {
        return Ok(None);
    }
    // El registro de fin de directorio (EOCD) está al final, seguido de un
    // comentario opcional de hasta 64 KiB.
    let tail_len = len.min((EOCD_LEN + MAX_COMMENT) as u64);
    let tail_start = len - tail_len;
    let tail = read_at(file, tail_start, tail_len as usize)?;
    let Some(eocd_pos) = find_eocd(&tail) else {
        return Ok(None);
    };
    let eocd = &tail[eocd_pos..];
    let eocd_abs = tail_start + eocd_pos as u64;
    let disk = u16le(eocd, 4);
    let cd_disk = u16le(eocd, 6);
    let mut count = u64::from(u16le(eocd, 10));
    let mut cd_size = u64::from(u32le(eocd, 12));
    let cd_offset = u32le(eocd, 16);
    // El directorio central termina justo donde empieza el EOCD (o el EOCD64).
    let mut cd_end = eocd_abs;

    if count == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        // ZIP64: los valores reales están en el registro EOCD64.
        let Some(locator_abs) = eocd_abs.checked_sub(EOCD64_LOCATOR_LEN) else {
            return Ok(None);
        };
        let locator = read_at(file, locator_abs, EOCD64_LOCATOR_LEN as usize)?;
        if u32le(&locator, 0) != EOCD64_LOCATOR_SIG {
            return Ok(None);
        }
        let eocd64_abs = u64le(&locator, 8);
        if eocd64_abs
            .checked_add(EOCD64_LEN as u64)
            .is_none_or(|end| end > locator_abs)
        {
            return Ok(None);
        }
        let record = read_at(file, eocd64_abs, EOCD64_LEN)?;
        if u32le(&record, 0) != EOCD64_SIG || u32le(&record, 16) != 0 || u32le(&record, 20) != 0 {
            return Ok(None);
        }
        count = u64le(&record, 32);
        cd_size = u64le(&record, 40);
        cd_end = eocd64_abs;
    } else if disk != 0 || cd_disk != 0 {
        return Ok(None); // ZIP multivolumen: no se analiza
    }

    if cd_size > MAX_CENTRAL_DIR || cd_size > cd_end {
        return Ok(None);
    }
    // Se calcula el inicio a partir del final (y no con el desplazamiento
    // declarado) para tolerar datos antepuestos, como en los autoextraíbles.
    let cd = read_at(file, cd_end - cd_size, cd_size as usize)?;
    Ok(parse_central_directory(&cd, count))
}

/// Analiza `count` cabeceras del directorio central. `None` si alguna es inválida.
fn parse_central_directory(cd: &[u8], count: u64) -> Option<Vec<ZipEntry>> {
    let mut entries = Vec::with_capacity(count.min(1 << 16) as usize);
    let mut pos = 0usize;
    for _ in 0..count {
        if pos + CENTRAL_HEADER_LEN > cd.len() || u32le(cd, pos) != CENTRAL_HEADER_SIG {
            return None;
        }
        let crc = u32le(cd, pos + 16);
        let mut size = u64::from(u32le(cd, pos + 24));
        let name_len = usize::from(u16le(cd, pos + 28));
        let extra_len = usize::from(u16le(cd, pos + 30));
        let comment_len = usize::from(u16le(cd, pos + 32));
        let name_start = pos + CENTRAL_HEADER_LEN;
        let extra_start = name_start + name_len;
        let next = extra_start + extra_len + comment_len;
        if next > cd.len() {
            return None;
        }
        if size == 0xFFFF_FFFF {
            size = zip64_uncompressed_size(&cd[extra_start..extra_start + extra_len])?;
        }
        // Algunos compresores de Windows usan `\` como separador.
        let name = cd[name_start..extra_start]
            .iter()
            .map(|&b| if b == b'\\' { b'/' } else { b })
            .collect();
        entries.push(ZipEntry { name, crc, size });
        pos = next;
    }
    Some(entries)
}

/// Tamaño sin comprimir del campo extra ZIP64 (es el primero cuando está presente).
fn zip64_uncompressed_size(mut extra: &[u8]) -> Option<u64> {
    while extra.len() >= 4 {
        let id = u16le(extra, 0);
        let len = usize::from(u16le(extra, 2));
        let data = extra.get(4..4 + len)?;
        if id == ZIP64_EXTRA_ID {
            return (data.len() >= 8).then(|| u64le(data, 0));
        }
        extra = &extra[4 + len..];
    }
    None
}

/// Posición del EOCD dentro de `tail`. Se prefiere el que cuadra exactamente con el
/// final (comentario incluido); si no, el más cercano al final que quepa.
fn find_eocd(tail: &[u8]) -> Option<usize> {
    let mut fallback = None;
    for i in (0..=tail.len().checked_sub(EOCD_LEN)?).rev() {
        if u32le(tail, i) != EOCD_SIG {
            continue;
        }
        let end = i + EOCD_LEN + usize::from(u16le(tail, i + 20));
        if end == tail.len() {
            return Some(i);
        }
        if end < tail.len() && fallback.is_none() {
            fallback = Some(i);
        }
    }
    fallback
}

fn read_at(file: &mut File, offset: u64, len: usize) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))?;
    let mut buffer = vec![0u8; len];
    file.read_exact(&mut buffer)?;
    Ok(buffer)
}

fn u16le(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32le(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
}

fn u64le(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
}

/// Utilidades para generar ZIP mínimos en las pruebas (sin dependencias externas).
#[cfg(test)]
pub(crate) mod test_support {
    /// CRC-32 (IEEE 802.3), versión bit a bit: suficiente para pruebas.
    pub fn crc32(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }

    /// Crea un ZIP sin compresión con las entradas dadas, la fecha DOS indicada
    /// y un comentario opcional.
    pub fn build_zip(entries: &[(&str, &[u8])], dos_time: u16, comment: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let offset = out.len() as u32;
            let crc = crc32(data);
            let size = data.len() as u32;
            let header = |sig: u32, central_dir: bool| {
                let mut h = Vec::new();
                h.extend_from_slice(&sig.to_le_bytes());
                if central_dir {
                    h.extend_from_slice(&20u16.to_le_bytes()); // versión creadora
                }
                h.extend_from_slice(&20u16.to_le_bytes()); // versión necesaria
                h.extend_from_slice(&0u16.to_le_bytes()); // flags
                h.extend_from_slice(&0u16.to_le_bytes()); // método: sin compresión
                h.extend_from_slice(&dos_time.to_le_bytes());
                h.extend_from_slice(&0x5B21u16.to_le_bytes()); // fecha DOS
                h.extend_from_slice(&crc.to_le_bytes());
                h.extend_from_slice(&size.to_le_bytes());
                h.extend_from_slice(&size.to_le_bytes());
                h.extend_from_slice(&(name.len() as u16).to_le_bytes());
                h.extend_from_slice(&0u16.to_le_bytes()); // extra
                if central_dir {
                    h.extend_from_slice(&0u16.to_le_bytes()); // comentario
                    h.extend_from_slice(&0u16.to_le_bytes()); // disco
                    h.extend_from_slice(&0u16.to_le_bytes()); // atributos internos
                    h.extend_from_slice(&0u32.to_le_bytes()); // atributos externos
                    h.extend_from_slice(&offset.to_le_bytes());
                }
                h.extend_from_slice(name.as_bytes());
                h
            };
            let local = header(0x0403_4b50, false);
            let central_header = header(0x0201_4b50, true);
            out.extend_from_slice(&local);
            out.extend_from_slice(data);
            central.extend_from_slice(&central_header);
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        out.extend_from_slice(comment);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{build_zip, crc32};
    use super::*;

    fn fingerprint_bytes(tag: &str, bytes: &[u8]) -> Option<Vec<u8>> {
        let path = std::env::temp_dir().join(format!(
            "bfind-archive-{tag}-{}.epub",
            std::process::id()
        ));
        std::fs::write(&path, bytes).unwrap();
        let result = fingerprint(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        result
    }

    #[test]
    fn crc32_de_referencia() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn ignora_marcadores_de_calibre_fechas_orden_y_comentario() {
        let base = build_zip(
            &[("mimetype", b"application/epub+zip"), ("OEBPS/c1.xhtml", b"<p>Hola</p>")],
            0x6000,
            b"",
        );
        let leido = build_zip(
            &[
                ("OEBPS/c1.xhtml", b"<p>Hola</p>"),
                ("mimetype", b"application/epub+zip"),
                ("META-INF/", b""),
                ("META-INF/calibre_bookmarks.txt", b"encoding=json+base64:xyz"),
            ],
            0x7123,
            b"comentario",
        );
        let a = fingerprint_bytes("base", &base).expect("ZIP válido");
        let b = fingerprint_bytes("leido", &leido).expect("ZIP válido");
        assert_eq!(a, b);
    }

    #[test]
    fn distinto_contenido_da_distinta_huella() {
        let a = build_zip(&[("OEBPS/c1.xhtml", b"<p>Hola</p>")], 0, b"");
        let b = build_zip(&[("OEBPS/c1.xhtml", b"<p>Adios</p>")], 0, b"");
        let c = build_zip(&[("OEBPS/c2.xhtml", b"<p>Hola</p>")], 0, b"");
        let fa = fingerprint_bytes("a", &a).unwrap();
        assert_ne!(fa, fingerprint_bytes("b", &b).unwrap());
        assert_ne!(fa, fingerprint_bytes("c", &c).unwrap());
    }

    #[test]
    fn archivos_que_no_son_zip_devuelven_none() {
        assert!(fingerprint_bytes("texto", b"esto no es un zip, solo texto plano").is_none());
        assert!(fingerprint_bytes("corto", b"PK").is_none());
        // Un ZIP truncado (sin parte del directorio central) tampoco se reconoce.
        let zip = build_zip(&[("a.txt", b"contenido")], 0, b"");
        let mut truncated = zip[..20].to_vec();
        truncated.extend_from_slice(&zip[zip.len() - 22..]);
        assert!(fingerprint_bytes("truncado", &truncated).is_none());
        // Solo carpetas y entradas volátiles: no hay contenido que comparar.
        let empty = build_zip(&[("META-INF/", b""), ("META-INF/calibre_bookmarks.txt", b"x")], 0, b"");
        assert!(fingerprint_bytes("vacio", &empty).is_none());
    }

    #[test]
    fn candidatos_por_extension() {
        assert!(is_candidate(Path::new("libro.EPUB")));
        assert!(is_candidate(Path::new("comic.cbz")));
        assert!(is_candidate(Path::new("datos.zip")));
        assert!(!is_candidate(Path::new("doc.pdf")));
        assert!(!is_candidate(Path::new("sin_extension")));
    }

    #[test]
    fn tamano_zip64_en_campo_extra() {
        let mut extra = Vec::new();
        extra.extend_from_slice(&0x9901u16.to_le_bytes()); // otro campo (AES)
        extra.extend_from_slice(&2u16.to_le_bytes());
        extra.extend_from_slice(&[0, 0]);
        extra.extend_from_slice(&ZIP64_EXTRA_ID.to_le_bytes());
        extra.extend_from_slice(&8u16.to_le_bytes());
        extra.extend_from_slice(&5_000_000_000u64.to_le_bytes());
        assert_eq!(zip64_uncompressed_size(&extra), Some(5_000_000_000));
        assert_eq!(zip64_uncompressed_size(&[1, 0]), None);
    }
}
