//! Presentación de resultados: lista con resaltado e hipervínculos, JSON o solo rutas.
//!
//! - Los colores y el resaltado se desactivan si la salida no es un terminal,
//!   si se pide `--no-color` o si existe la variable de entorno `NO_COLOR`.
//! - Los hipervínculos OSC 8 solo se emiten en un terminal (nunca en tuberías).
//! - `--json` y `--paths-only` producen siempre texto sin adornos.

use std::io::{Write, stdout};
use std::ops::Range;
use std::path::Path;

use anyhow::Result;
use chrono::DateTime;
use crossterm::style::{Attribute, Color, Stylize};
use ratatui::text::Span;
use serde::Serialize;

use crate::links::{LinkTarget, link_for, osc8};
use crate::search::{Entry, Hit};

/// Opciones de presentación de una lista de resultados.
#[derive(Clone, Copy, Debug)]
pub struct PrintOptions {
    pub color: bool,
    pub links: Option<LinkTarget>,
    pub json: bool,
    pub paths_only: bool,
}

#[derive(Serialize)]
struct JsonResult {
    path: String,
    rel: String,
    name: String,
    is_dir: bool,
    size: u64,
    mtime: String,
    link: Option<String>,
}

#[derive(Serialize)]
struct JsonOutput {
    query: String,
    root: String,
    count: usize,
    results: Vec<JsonResult>,
}

/// Imprime los resultados según las opciones: rutas, JSON o lista formateada.
pub fn print_hits(hits: &[Hit], root: &Path, query: &str, opts: &PrintOptions) -> Result<()> {
    let mut out = std::io::BufWriter::new(stdout().lock());

    if opts.paths_only {
        for hit in hits {
            writeln!(out, "{}", hit.entry.path().display())?;
        }
        return Ok(());
    }

    if opts.json {
        let results: Vec<JsonResult> = hits
            .iter()
            .map(|hit| {
                let entry = &hit.entry;
                JsonResult {
                    path: entry.path().display().to_string(),
                    rel: entry.display(),
                    name: entry.name.clone(),
                    is_dir: entry.is_dir,
                    size: entry.size,
                    mtime: mtime_rfc3339(entry),
                    link: opts.links.map(|target| link_for(&entry.path(), target).0),
                }
            })
            .collect();
        let document = JsonOutput {
            query: query.to_string(),
            root: root.display().to_string(),
            count: results.len(),
            results,
        };
        serde_json::to_writer_pretty(&mut out, &document)?;
        writeln!(out)?;
        return Ok(());
    }

    let width = if opts.links.is_some() {
        terminal_width()
    } else {
        None
    };
    for hit in hits {
        writeln!(out, "{}", render_hit(hit, opts, width))?;
    }
    out.flush()?;
    Ok(())
}

/// Ancho de columnas del terminal, si se puede consultar.
pub fn terminal_width() -> Option<u16> {
    crossterm::terminal::size().ok().map(|(columns, _)| columns)
}

/// Una línea de resultado: ruta resaltada y, a la derecha, el hipervínculo.
pub fn render_hit(hit: &Hit, opts: &PrintOptions, width: Option<u16>) -> String {
    let entry = &hit.entry;
    let mut segments = name_segments(entry, &hit.ranges);

    let link = opts.links.map(|target| {
        let (url, raw_label) = link_for(&entry.path(), target);
        let visible_len = raw_label.chars().count();
        let label = if opts.color {
            format!("{}", raw_label.dark_grey())
        } else {
            raw_label.to_string()
        };
        (osc8(&url, &label), visible_len)
    });

    // Tamaño entre corchetes para archivos; las carpetas (size = 0) no lo muestran.
    let size_block: Option<(String, usize)> = if entry.is_dir {
        None
    } else {
        let size_raw = format!("[{}]", format_size_short(entry.size));
        // La longitud visible se calcula ANTES de aplicar los códigos ANSI.
        let size_len = size_raw.chars().count();
        let text = TextKind::Dim.apply(&size_raw, opts.color);
        Some((text, size_len))
    };
    let size_extra = if let Some((_, size_len)) = &size_block {
        2 + *size_len // "  " + "[tamaño]"
    } else {
        0
    };

    if let (Some(width), Some((_, label_len))) = (width, &link) {
        let reserved = size_extra + label_len + 3; // "  " + margen
        let available = (width as usize).saturating_sub(reserved);
        truncate_segments(&mut segments, available);
    }

    let mut line = String::new();
    for (text, style) in &segments {
        line.push_str(&style.apply(text, opts.color));
    }
    if let Some((size_text, _)) = &size_block {
        line.push_str("  ");
        line.push_str(size_text);
    }
    if let Some((link, label_len)) = link {
        let used: usize =
            segments.iter().map(|(text, _)| text.chars().count()).sum::<usize>() + size_extra;
        let pad = width
            .map(|width| (width as usize).saturating_sub(used + label_len + 1))
            .unwrap_or(2)
            .max(2);
        line.push_str(&" ".repeat(pad));
        line.push_str(&link);
    }
    line
}

/// Estilo aplicable a un fragmento de texto.
#[derive(Clone, Copy, Debug)]
pub enum TextKind {
    /// Parte del nombre que coincide con la consulta.
    Match,
    /// Nombre de una carpeta.
    Directory,
    /// Nombre de un archivo.
    File,
    /// Directorio contenedor (prefijo de la ruta relativa).
    Prefix,
    /// Detalles secundarios.
    Dim,
    /// Cabecera de grupo de duplicados.
    Header,
}

impl TextKind {
    /// Devuelve el texto con los códigos ANSI correspondientes (o tal cual, sin color).
    pub fn apply(self, text: &str, color: bool) -> String {
        if !color {
            return text.to_string();
        }
        match self {
            TextKind::Match => format!("{}", text.with(Color::Yellow).attribute(Attribute::Bold)),
            TextKind::Directory => format!("{}", text.with(Color::Cyan).attribute(Attribute::Bold)),
            TextKind::File => text.to_string(),
            TextKind::Prefix => format!("{}", text.dark_grey()),
            TextKind::Dim => format!("{}", text.dark_grey()),
            TextKind::Header => format!("{}", text.with(Color::Green).attribute(Attribute::Bold)),
        }
    }

    /// Equivalente como estilo de ratatui.
    pub fn style(self) -> ratatui::style::Style {
        use ratatui::style::{Modifier, Style};
        let base = Style::default();
        match self {
            TextKind::Match => base
                .fg(ratatui::style::Color::Yellow)
                .add_modifier(Modifier::BOLD),
            TextKind::Directory => base
                .fg(ratatui::style::Color::Cyan)
                .add_modifier(Modifier::BOLD),
            TextKind::File => base,
            TextKind::Prefix | TextKind::Dim => base.fg(ratatui::style::Color::DarkGray),
            TextKind::Header => base
                .fg(ratatui::style::Color::Green)
                .add_modifier(Modifier::BOLD),
        }
    }
}

/// Trocea la ruta relativa mostrada en fragmentos `(texto, tipo)`, resaltando los
/// rangos que coinciden con la consulta dentro del nombre.
pub fn name_segments(entry: &Entry, ranges: &[Range<usize>]) -> Vec<(String, TextKind)> {
    let display = entry.display();
    let mut segments = Vec::new();
    if let Some(prefix) = display.strip_suffix(&entry.name)
        && !prefix.is_empty()
    {
        segments.push((prefix.to_string(), TextKind::Prefix));
    }
    let base_kind = if entry.is_dir {
        TextKind::Directory
    } else {
        TextKind::File
    };
    let name = &entry.name;
    let mut last = 0;
    for range in ranges {
        if range.start < last || range.end > name.len() {
            continue;
        }
        if range.start > last {
            segments.push((name[last..range.start].to_string(), base_kind));
        }
        segments.push((name[range.start..range.end].to_string(), TextKind::Match));
        last = range.end;
    }
    if last < name.len() {
        segments.push((name[last..].to_string(), base_kind));
    }
    if entry.is_dir {
        // El separador final distingue carpetas de archivos también sin colores.
        if let Some(last_segment) = segments.last_mut() {
            last_segment.0.push(std::path::MAIN_SEPARATOR);
        }
    }
    segments
}

/// Igual que [`name_segments`], como fragmentos de ratatui.
pub fn name_spans(entry: &Entry, ranges: &[Range<usize>]) -> Vec<Span<'static>> {
    name_segments(entry, ranges)
        .into_iter()
        .map(|(text, kind)| Span::styled(text, kind.style()))
        .collect()
}

/// Recorta los fragmentos a `max_chars` caracteres visibles, añadiendo `…` si hizo falta.
fn truncate_segments(segments: &mut [(String, TextKind)], max_chars: usize) {
    let total: usize = segments.iter().map(|(text, _)| text.chars().count()).sum();
    if total <= max_chars || max_chars == 0 {
        return;
    }
    let mut budget = max_chars.saturating_sub(1); // hueco para "…"
    for segment in segments.iter_mut() {
        let mut kept = String::new();
        for ch in segment.0.chars() {
            if budget == 0 {
                break;
            }
            kept.push(ch);
            budget -= 1;
        }
        segment.0 = kept;
    }
    if let Some(last) = segments.last_mut() {
        last.0.push('…');
    }
}

/// Tamaño legible en unidades binarias (`1,5 MiB`).
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        let text = if value < 10.0 {
            format!("{value:.1}")
        } else {
            format!("{value:.0}")
        };
        format!("{} {}", text.replace('.', ","), UNITS[unit])
    }
}

/// Tamaño legible con unidades cortas (`1,5 KB`), apto para inline.
pub fn format_size_short(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        let text = if value < 10.0 {
            format!("{value:.1}")
        } else {
            format!("{value:.0}")
        };
        format!("{} {}", text.replace('.', ","), UNITS[unit])
    }
}

/// Fecha de modificación de una entrada en RFC 3339 (zona horaria local).
pub fn mtime_rfc3339(entry: &Entry) -> String {
    DateTime::<chrono::Local>::from(entry.mtime()).to_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn entry(rel: &str, is_dir: bool) -> Entry {
        Entry {
            root: PathBuf::from("/raiz"),
            rel: PathBuf::from(rel),
            name: Path::new(rel)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            is_dir,
            size: 10,
            mtime_ns: 0,
        }
    }

    #[test]
    fn formatos_de_tamano() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1536), "1,5 KiB");
        assert_eq!(format_size(10 * 1024 * 1024), "10 MiB");
    }

    #[test]
    fn segmentos_resaltan_la_coincidencia() {
        let e = entry("src/Informatica.md", false);
        let ranges = std::slice::from_ref(&(3..13));
        let segs = name_segments(&e, ranges);
        let joined: String = segs.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(joined, "src/Informatica.md");
        assert_eq!(
            segs.iter()
                .filter(|(_, k)| matches!(k, TextKind::Match))
                .count(),
            1
        );
    }

    #[test]
    fn las_carpetas_terminan_en_separador() {
        let e = entry("docs", true);
        let ranges: [std::ops::Range<usize>; 0] = [];
        let segs = name_segments(&e, &ranges);
        assert!(segs.last().unwrap().0.ends_with(std::path::MAIN_SEPARATOR));
    }

    #[test]
    fn el_enlace_se_alinea_a_la_derecha_y_es_osc8() {
        let hit = Hit {
            entry: entry("docs/informatica.md", false),
            ranges: std::iter::once(5..16).collect(),
        };
        let opts = PrintOptions {
            color: false,
            links: Some(LinkTarget::File),
            json: false,
            paths_only: false,
        };
        let line = render_hit(&hit, &opts, Some(60));
        // 19 de ruta + "  [10 B]" (8) + relleno + «↗ carpeta» (9) + 1 de margen = 60.
        let (text, rest) = line.split_once(".md").unwrap();
        assert_eq!(text, "docs/informatica");
        let size_padding_and_link =
            format!("  [10 B]{}{}", " ".repeat(23), "\x1b]8;;file:///");
        assert!(rest.starts_with(&size_padding_and_link), "{line:?}");
        assert!(rest.ends_with("↗ carpeta\x1b]8;;\x1b\\"), "{line:?}");
    }

    #[test]
    fn la_linea_larga_se_recorta_para_dejar_sitio_al_enlace() {
        let hit = Hit {
            entry: entry("docs/informatica.md", false),
            ranges: vec![],
        };
        let opts = PrintOptions {
            color: false,
            links: Some(LinkTarget::File),
            json: false,
            paths_only: false,
        };
        // Ancho 30: reserved = 8 ("  [10 B]") + 9 (etiqueta) + 3 = 20 → quedan 10 para la ruta.
        let line = render_hit(&hit, &opts, Some(30));
        assert!(line.starts_with("docs/info…"), "{line:?}");
        assert!(line.contains("…  [10 B]  "), "{line:?}");
        assert!(line.contains("\x1b]8;;file:///"), "{line:?}");
        assert!(line.ends_with("\x1b]8;;\x1b\\"), "{line:?}");
        assert_eq!(strip_ansi(&line).chars().count(), 30 - 1);
    }

    #[test]
    fn el_enlace_con_color_no_cuenta_codigos_ansi_en_el_ancho() {
        let hit = Hit {
            entry: entry("docs/informatica.md", false),
            ranges: vec![],
        };
        let plain = render_hit(
            &hit,
            &PrintOptions {
                color: false,
                links: Some(LinkTarget::File),
                json: false,
                paths_only: false,
            },
            Some(40),
        );
        let colored = render_hit(
            &hit,
            &PrintOptions {
                color: true,
                links: Some(LinkTarget::File),
                json: false,
                paths_only: false,
            },
            Some(40),
        );
        assert!(plain.starts_with("docs/informatica.md"), "{plain:?}");
        // Con color tampoco debe truncarse el nombre por culpa de los códigos ANSI,
        // ni los códigos del [tamaño] deben descuadrar el ancho visible.
        assert!(
            colored.contains("informatica.md"),
            "nombre truncado erróneamente: {colored:?}"
        );
        assert!(strip_ansi(&colored).contains("[10 B]"), "{colored:?}");
        assert_eq!(
            strip_ansi(&plain).chars().count(),
            strip_ansi(&colored).chars().count(),
            "el color cambia el ancho visible"
        );
        assert_eq!(strip_ansi(&plain).chars().count(), 40 - 1);
    }

    #[test]
    fn sin_enlaces_no_emite_osc8() {
        let hit = Hit {
            entry: entry("docs/informatica.md", false),
            ranges: vec![],
        };
        let line = render_hit(
            &hit,
            &PrintOptions {
                color: false,
                links: None,
                json: false,
                paths_only: false,
            },
            Some(80),
        );
        assert!(!line.contains("\x1b]8;;"));
        assert_eq!(line, "docs/informatica.md  [10 B]");
    }

    #[test]
    fn formatos_de_tamano_cortos() {
        assert_eq!(format_size_short(0), "0 B");
        assert_eq!(format_size_short(512), "512 B");
        assert_eq!(format_size_short(1023), "1023 B");
        assert_eq!(format_size_short(1024), "1,0 KB");
        assert_eq!(format_size_short(1536), "1,5 KB");
        assert_eq!(format_size_short(10 * 1024), "10 KB");
        assert_eq!(format_size_short(10 * 1024 * 1024), "10 MB");
        assert_eq!(format_size_short(2_576_980_378), "2,4 GB");
        assert_eq!(format_size_short(5 * 1024u64.pow(4)), "5,0 TB");
    }

    #[test]
    fn las_carpetas_no_muestran_tamano() {
        let hit = Hit {
            entry: entry("docs", true),
            ranges: vec![],
        };
        let line = render_hit(
            &hit,
            &PrintOptions {
                color: false,
                links: None,
                json: false,
                paths_only: false,
            },
            Some(80),
        );
        assert_eq!(line, format!("docs{}", std::path::MAIN_SEPARATOR));
        assert!(!line.contains('['), "{line:?}");
    }

    #[test]
    fn el_tamano_con_color_mantiene_el_ancho_visible() {
        let hit = Hit {
            entry: entry("docs/informatica.md", false),
            ranges: vec![],
        };
        let plain = render_hit(
            &hit,
            &PrintOptions {
                color: false,
                links: None,
                json: false,
                paths_only: false,
            },
            Some(80),
        );
        let colored = render_hit(
            &hit,
            &PrintOptions {
                color: true,
                links: None,
                json: false,
                paths_only: false,
            },
            Some(80),
        );
        assert_eq!(plain, "docs/informatica.md  [10 B]");
        assert_ne!(plain, colored, "debería haber códigos ANSI");
        assert!(strip_ansi(&colored).contains("[10 B]"), "{colored:?}");
        assert_eq!(
            strip_ansi(&colored).chars().count(),
            strip_ansi(&plain).chars().count()
        );
    }

    /// Elimina secuencias de escape ANSI para medir la longitud real en pantalla.
    fn strip_ansi(text: &str) -> String {
        let mut out = String::new();
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch != '\x1b' {
                out.push(ch);
                continue;
            }
            match chars.next() {
                Some('[') => {
                    // CSI … finalizado por 'm'.
                    for next in chars.by_ref() {
                        if next == 'm' {
                            break;
                        }
                    }
                }
                Some(']') => {
                    // OSC … finalizado por ST («ESC \»), como los hipervínculos OSC 8.
                    for next in chars.by_ref() {
                        if next == '\x1b' {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }
}
