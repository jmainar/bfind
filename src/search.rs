//! Comparación de nombres (subcadena / regex) y filtros por tamaño, extensión y fecha.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime};
use regex::{Regex, RegexBuilder};

use crate::normalize::{map_range, normalize, normalize_map};

/// Un archivo o carpeta encontrado dentro de una raíz de búsqueda.
///
/// `root` es la ruta absoluta (canónica) de la raíz y `rel` la ruta relativa a ella,
/// de modo que la ruta completa siempre es `root.join(rel)`.
#[derive(Clone, Debug)]
pub struct Entry {
    pub root: PathBuf,
    pub rel: PathBuf,
    /// Nombre del archivo o carpeta (último componente de `rel`).
    pub name: String,
    pub is_dir: bool,
    /// Tamaño en bytes; `0` para carpetas.
    pub size: u64,
    /// Instante de modificación en nanosegundos desde la época Unix.
    pub mtime_ns: i64,
}

impl Entry {
    /// Ruta absoluta de la entrada.
    pub fn path(&self) -> PathBuf {
        self.root.join(&self.rel)
    }

    /// Texto con el que se muestra la entrada: la ruta relativa a la raíz.
    pub fn display(&self) -> String {
        if self.rel.as_os_str().is_empty() {
            ".".to_string()
        } else {
            self.rel.to_string_lossy().into_owned()
        }
    }

    /// Instante de modificación como [`SystemTime`].
    pub fn mtime(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_nanos(self.mtime_ns.max(0) as u64)
    }
}

/// Criterio de coincidencia sobre el nombre de la entrada.
#[derive(Clone, Debug)]
pub enum Matcher {
    /// Consulta vacía: coincide con todo.
    All,
    /// Subcadena insensible a mayúsculas y tildes (modo por defecto).
    Substring(String),
    /// Subcadena sensible a mayúsculas (`-s`), sin normalizar.
    SubstringExact(String),
    /// Expresión regular (`-r`).
    Regex(Regex),
}

impl Matcher {
    /// Construye el comparador a partir del texto de consulta y los flags.
    pub fn new(query: &str, case_sensitive: bool, regex: bool) -> Result<Self> {
        if query.is_empty() {
            return Ok(Self::All);
        }
        if regex {
            let re = RegexBuilder::new(query)
                .case_insensitive(!case_sensitive)
                .build()
                .context("expresión regular inválida")?;
            Ok(Self::Regex(re))
        } else if case_sensitive {
            Ok(Self::SubstringExact(query.to_string()))
        } else {
            Ok(Self::Substring(normalize(query)))
        }
    }

    /// Devuelve los rangos de bytes de las coincidencias dentro de `name`,
    /// o `None` si el nombre no coincide.
    pub fn find(&self, name: &str) -> Option<Vec<Range<usize>>> {
        match self {
            Self::All => Some(Vec::new()),
            Self::SubstringExact(needle) => {
                Some(find_plain(name, needle)).filter(|r| !r.is_empty())
            }
            Self::Substring(needle) => {
                let (flat, map) = normalize_map(name);
                let ranges: Vec<Range<usize>> = find_plain_char_ranges(&flat, needle)
                    .iter()
                    .filter_map(|(start, end)| map_range(&map, name, *start, *end))
                    .collect();
                (!ranges.is_empty()).then_some(ranges)
            }
            Self::Regex(re) => {
                let ranges: Vec<Range<usize>> =
                    re.find_iter(name).map(|m| m.start()..m.end()).collect();
                (!ranges.is_empty()).then_some(ranges)
            }
        }
    }

    /// Si el modo es subcadena insensible, devuelve la aguja normalizada
    /// (sirve para prefiltrar en SQL sobre `name_norm`).
    pub fn plain_needle(&self) -> Option<&str> {
        match self {
            Self::Substring(needle) => Some(needle),
            _ => None,
        }
    }
}

/// Coincidencias no solapadas de `needle` en `haystack`, como rangos de bytes.
fn find_plain(haystack: &str, needle: &str) -> Vec<Range<usize>> {
    if needle.is_empty() {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let mut from = 0;
    while let Some(pos) = haystack[from..].find(needle) {
        let start = from + pos;
        let end = start + needle.len();
        ranges.push(start..end);
        from = end;
    }
    ranges
}

/// Igual que [`find_plain`], pero con índices en *caracteres* (el texto plano puede
/// tener una longitud en bytes distinta a la del nombre original).
fn find_plain_char_ranges(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    if needle.is_empty() {
        return Vec::new();
    }
    let needle_chars = needle.chars().count();
    let mut ranges = Vec::new();
    let mut from = 0;
    while let Some(pos) = haystack[from..].find(needle) {
        let start_byte = from + pos;
        let end_byte = start_byte + needle.len();
        let start_char = haystack[..start_byte].chars().count();
        ranges.push((start_char, start_char + needle_chars));
        from = end_byte;
    }
    ranges
}

/// Convierte una aguja en un patrón `LIKE` de SQL (con comodines a ambos lados)
/// escapando `%`, `_` y `\`, que de lo contrario actuarían como comodines.
pub fn like_pattern(needle: &str) -> String {
    let mut escaped = String::with_capacity(needle.len() + 2);
    for ch in needle.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    format!("%{escaped}%")
}

/// Restricción por fecha de modificación.
#[derive(Clone, Debug)]
pub enum Modified {
    /// Modificado en o después de esta fecha (`>2025-01-01`, `7d`, `2025-01-01`).
    After(DateTime<Local>),
    /// Modificado antes de esta fecha (`<2025-01-01`).
    Before(DateTime<Local>),
}

/// Conjunto de filtros aplicados a cada entrada, independientemente del texto de búsqueda.
#[derive(Clone, Debug, Default)]
pub struct Filters {
    /// `--ext rs,toml`: solo archivos con estas extensiones (sin punto, insensible a mayúsculas).
    pub exts: Option<Vec<String>>,
    /// `--min-size`: tamaño mínimo en bytes.
    pub min_size: Option<u64>,
    /// `--max-size`: tamaño máximo en bytes.
    pub max_size: Option<u64>,
    /// `--modified`: restricción por fecha de modificación.
    pub modified: Option<Modified>,
}

impl Filters {
    /// `true` si la entrada pasa todos los filtros.
    pub fn accepts(&self, entry: &Entry) -> bool {
        if let Some(exts) = &self.exts {
            if entry.is_dir {
                return false;
            }
            let ext = entry
                .rel
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if !exts.contains(&ext) {
                return false;
            }
        }
        if entry.is_dir && (self.min_size.is_some() || self.max_size.is_some()) {
            return false;
        }
        if self.min_size.is_some_and(|min| entry.size < min) {
            return false;
        }
        if self.max_size.is_some_and(|max| entry.size > max) {
            return false;
        }
        match self.modified {
            Some(Modified::After(limit)) => entry.mtime() >= SystemTime::from(limit),
            Some(Modified::Before(limit)) => entry.mtime() < SystemTime::from(limit),
            None => true,
        }
    }
}

/// Interpreta una lista de extensiones separada por comas: `"rs, .TOML"` → `["rs", "toml"]`.
pub fn parse_extensions(spec: &str) -> Vec<String> {
    spec.split(',')
        .map(|ext| ext.trim().trim_start_matches('.').to_lowercase())
        .filter(|ext| !ext.is_empty())
        .collect()
}

/// Interpreta un tamaño con sufijo: `500`, `4k`, `1.5MB`, `2GiB`, `10gb`.
///
/// Sin sufijo o `b` → bytes. El sufijo suelto (`k`, `m`, `g`, `t`) y `KiB/MiB/...`
/// son potencias de 1024; `KB/MB/...` son potencias de 1000.
pub fn parse_size(spec: &str) -> Result<u64> {
    let lower = spec.trim().to_ascii_lowercase();
    let split = lower
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(lower.len());
    let (number, unit) = lower.split_at(split);
    let value: f64 = number
        .trim()
        .parse()
        .with_context(|| format!("tamaño inválido: `{spec}`"))?;

    let unit = unit.trim();
    let multiplier = match unit {
        "" | "b" => 1.0,
        "k" | "ki" | "kib" => 1024.0,
        "m" | "mi" | "mib" => 1024.0 * 1024.0,
        "g" | "gi" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "ti" | "tib" => 1024.0f64.powi(4),
        "kb" => 1_000.0,
        "mb" => 1_000_000.0,
        "gb" => 1_000_000_000.0,
        "tb" => 1_000_000_000_000.0,
        _ => bail!("unidad de tamaño desconocida en `{spec}` (use k, m, g, t, kb, mb, ...)"),
    };

    let total = value * multiplier;
    if !total.is_finite() || total < 0.0 || total > u64::MAX as f64 {
        bail!("tamaño fuera de rango: `{spec}`");
    }
    Ok(total.round() as u64)
}

/// Interpreta `--modified`: una duración hacia atrás (`7d`, `24h`, `30m`, `2w`),
/// una fecha `YYYY-MM-DD` (opcionalmente con hora `YYYY-MM-DDTHH:MM:SS`), o una
/// comparación con `>` o `<` delante (`>2025-01-01`).
pub fn parse_modified(spec: &str) -> Result<Modified> {
    let spec = spec.trim();
    let (before, rest) = match spec.chars().next() {
        Some('>') => (false, tail(spec)),
        Some('<') => (true, tail(spec)),
        _ => (false, spec),
    };
    let limit = parse_date_limit(rest.trim())
        .with_context(|| format!("fecha de modificación inválida: `{spec}`"))?;
    Ok(if before {
        Modified::Before(limit)
    } else {
        Modified::After(limit)
    })
}

/// `spec` sin su primer carácter (los operadores `>` y `<` ocupan un byte, pero el
/// resto de la cadena puede ser UTF-8 multibyte, así que se recorta por límites de carácter).
fn tail(spec: &str) -> &str {
    spec.char_indices()
        .nth(1)
        .map_or("", |(idx, _)| &spec[idx..])
}

fn parse_date_limit(spec: &str) -> Option<DateTime<Local>> {
    if let Some(duration) = parse_duration(spec) {
        return Some(Local::now() - duration);
    }
    if let Ok(dt) = NaiveDateTime::parse_from_str(spec, "%Y-%m-%dT%H:%M:%S") {
        return dt.and_local_timezone(Local).single();
    }
    if let Ok(date) = NaiveDate::parse_from_str(spec, "%Y-%m-%d") {
        return date
            .and_hms_opt(0, 0, 0)
            .and_then(|dt| dt.and_local_timezone(Local).single());
    }
    None
}

/// Duración como `7d`, `24h`, `90m`, `2w`, `30s` (un número sin unidad son días).
fn parse_duration(spec: &str) -> Option<Duration> {
    let split = spec
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(spec.len());
    let (number, unit) = spec.split_at(split);
    let value: f64 = number.trim().parse().ok()?;
    let seconds = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "d" | "dias" | "días" | "days" => value * 86_400.0,
        "h" | "horas" | "hours" => value * 3_600.0,
        "m" | "min" | "minutos" => value * 60.0,
        "s" | "seg" | "segundos" => value,
        "w" | "semanas" | "weeks" => value * 604_800.0,
        _ => return None,
    };
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    Duration::try_from_secs_f64(seconds).ok()
}

/// Una entrada que coincide, junto con los rangos resaltados dentro de su nombre.
#[derive(Clone, Debug)]
pub struct Hit {
    pub entry: Entry,
    pub ranges: Vec<Range<usize>>,
}

/// Aplica los filtros y el criterio de coincidencia a todas las entradas.
/// El resultado se ordena por ruta (insensible a mayúsculas). Solo se clonan las
/// entradas que coinciden, de modo que es barato reutilizarlo al filtrar en vivo.
pub fn run(entries: &[Entry], matcher: &Matcher, filters: &Filters) -> Vec<Hit> {
    let mut hits: Vec<Hit> = entries
        .iter()
        .filter(|entry| filters.accepts(entry))
        .filter_map(|entry| {
            matcher.find(&entry.name).map(|ranges| Hit {
                entry: entry.clone(),
                ranges,
            })
        })
        .collect();
    hits.sort_by_cached_key(|hit| hit.entry.display().to_lowercase());
    hits
}

/// Ruta relativa (para mostrar) de una ruta absoluta dentro de `root`.
pub fn relative_display(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .map(|rel| rel.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, size: u64, is_dir: bool) -> Entry {
        Entry {
            root: PathBuf::from("/raiz"),
            rel: PathBuf::from(name),
            name: name.to_string(),
            is_dir,
            size,
            mtime_ns: 0,
        }
    }

    #[test]
    fn subcadena_insensible_a_tildes_y_mayusculas() {
        let matcher = Matcher::new("informatica", false, false).unwrap();
        assert!(matcher.find("01-INFORMÁTICA.md").is_some());
        assert!(matcher.find("info.md").is_none());

        let matcher = Matcher::new("AGIL", false, false).unwrap();
        assert!(matcher.find("método ágil.rs").is_some());
    }

    #[test]
    fn sensible_a_mayusculas() {
        let matcher = Matcher::new("Main", true, false).unwrap();
        assert!(matcher.find("Main.rs").is_some());
        assert!(matcher.find("main.rs").is_none());
    }

    #[test]
    fn regex_sensible_por_defecto_a_flag() {
        let matcher = Matcher::new(r"^IMG_\d{4}\.jpg$", false, true).unwrap();
        assert!(matcher.find("IMG_2024.jpg").is_some());
        assert!(matcher.find("IMG_2024.JPG").is_some());
        assert!(matcher.find("IMG_2024.jpg.bak").is_none());
    }

    #[test]
    fn resalta_sobre_el_texto_original() {
        let matcher = Matcher::new("e", false, false).unwrap();
        let ranges = matcher.find("aÉb").unwrap();
        assert_eq!(ranges, vec![1..3]);
    }

    #[test]
    fn parsea_tamanos() {
        assert_eq!(parse_size("500").unwrap(), 500);
        assert_eq!(parse_size("4k").unwrap(), 4096);
        assert_eq!(parse_size("1.5MB").unwrap(), 1_500_000);
        assert_eq!(parse_size("2 GiB").unwrap(), 2 * 1024 * 1024 * 1024);
        assert!(parse_size("-1").is_err());
        assert!(parse_size("3 manzanas").is_err());
    }

    #[test]
    fn parsea_fechas_de_modificacion() {
        assert!(matches!(parse_modified("7d").unwrap(), Modified::After(_)));
        assert!(matches!(
            parse_modified("<2025-01-01").unwrap(),
            Modified::Before(_)
        ));
        assert!(parse_modified("mañana").is_err());
    }

    #[test]
    fn filtros_por_extension_y_tamano() {
        let filters = Filters {
            exts: Some(parse_extensions("rs, .TOML")),
            min_size: Some(10),
            ..Filters::default()
        };
        assert!(filters.accepts(&entry("main.rs", 20, false)));
        assert!(filters.accepts(&entry("Cargo.TOML", 20, false)));
        assert!(!filters.accepts(&entry("main.rs", 5, false)));
        assert!(!filters.accepts(&entry("main.rs", 20, true)));
        assert!(!filters.accepts(&entry("main.txt", 20, false)));
    }

    #[test]
    fn patron_like_escapa_comodines() {
        assert_eq!(like_pattern("a%b_c"), "%a\\%b\\_c%");
    }

    #[test]
    fn caracteres_multibyte_no_producen_panic() {
        // Antes de la corrección, `find_plain_char_ranges` indexaba un Vec de
        // caracteres con un offset en bytes y entraba en panic con ß, griego o emoji.
        let matcher = Matcher::new("a", false, false).unwrap();
        assert_eq!(
            matcher.find("ßa").as_deref(),
            Some(std::slice::from_ref(&(2..3)))
        );

        let matcher = Matcher::new("γ", false, false).unwrap();
        assert_eq!(
            matcher.find("αβγ").as_deref(),
            Some(std::slice::from_ref(&(4..6)))
        );

        let matcher = Matcher::new("nota", false, false).unwrap();
        assert!(matcher.find("📁_nota.txt").is_some());
    }

    #[test]
    fn regex_invalida_devuelve_error_sin_panic() {
        assert!(Matcher::new("[unclosed", false, true).is_err());
        assert!(Matcher::new("(?P<bad", true, true).is_err());
    }

    #[test]
    fn insensible_a_ene_y_tildes() {
        let matcher = Matcher::new("nino", false, false).unwrap();
        assert!(matcher.find("niño.txt").is_some());
        assert!(matcher.find("NIÑO.TXT").is_some());

        let matcher = Matcher::new("informacion", false, false).unwrap();
        assert!(matcher.find("información.pdf").is_some());
    }
}
