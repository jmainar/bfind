//! Detección de archivos duplicados por contenido (`bfind dup`).
//!
//! Pipeline en tres fases, de la más barata a la más cara, para leer lo mínimo
//! imprescindible:
//!
//! 1. **Tamaño exacto**: dos archivos con distinto tamaño no pueden ser iguales.
//!    Solo siguen los grupos de dos o más archivos con el mismo tamaño.
//! 2. **Hash parcial**: BLAKE3 de los primeros y últimos 64 KiB de cada archivo
//!    (o del archivo completo si mide ≤ 128 KiB).
//! 3. **Hash completo**: BLAKE3 de todo el archivo, en paralelo con `rayon`.
//!    Los hashes se cachean en el índice SQLite por `(path, size, mtime_ns)`; antes
//!    de reutilizar un hash cacheado se comprueba que el hash parcial siga siendo el
//!    mismo, por si el archivo cambió sin que la fecha tuviera más precisión.
//!
//! Además, salvo con `--exact`, los contenedores ZIP (EPUB, CBZ, ZIP) se comparan
//! por su **contenido interno** ([`crate::archive`]): nombre, CRC-32 y tamaño de
//! cada entrada, sin tener en cuenta fechas, compresión ni entradas volátiles como
//! los marcadores de lectura de Calibre. Así, dos EPUB del mismo libro que solo
//! difieren en esos metadatos se agrupan aunque sus bytes (o su tamaño) no coincidan.
//!
//! Ambos criterios se combinan en componentes conexas: si `a.epub` es idéntico a
//! `copia.bak` y equivalente a `b.epub`, los tres forman un único grupo. Un grupo es
//! [`DupKind::Exact`] si todos sus archivos son idénticos byte a byte y
//! [`DupKind::Equivalent`] si alguno solo coincide en el contenido interno.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::Serialize;

use crate::archive;
use crate::cli::ExportFormat;
use crate::ignore_rules::{WalkOptions, walk_entries};
use crate::index::Index;
use crate::links::link_for;
use crate::output::{PrintOptions, format_size};

/// Bytes leídos al inicio y al final de cada archivo en la fase de hash parcial.
pub const PARTIAL_BYTES: u64 = 64 * 1024;

/// Criterio por el que coinciden los archivos de un grupo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DupKind {
    /// Idénticos byte a byte (mismo hash BLAKE3 del archivo completo).
    Exact,
    /// Contenedores ZIP (EPUB, CBZ, ZIP) con el mismo contenido interno; difieren
    /// solo en metadatos del contenedor o en entradas volátiles.
    Equivalent,
}

impl DupKind {
    /// Prefijo con que se muestra el hash del grupo.
    pub fn hash_label(self) -> &'static str {
        match self {
            Self::Exact => "blake3",
            Self::Equivalent => "zip-crc",
        }
    }

    /// Valor del campo `tipo` en JSON y CSV.
    pub fn json_name(self) -> &'static str {
        match self {
            Self::Exact => "identico",
            Self::Equivalent => "equivalente",
        }
    }
}

/// Un archivo de un grupo de duplicados.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DupFile {
    pub path: PathBuf,
    /// Tamaño en bytes (puede variar dentro de un grupo [`DupKind::Equivalent`]).
    pub size: u64,
}

/// Un grupo de archivos con contenido idéntico o equivalente.
#[derive(Clone, Debug)]
pub struct DupGroup {
    pub kind: DupKind,
    /// Hash en hexadecimal: BLAKE3 del archivo ([`DupKind::Exact`]) o huella del
    /// contenido interno del ZIP ([`DupKind::Equivalent`]).
    pub hash: String,
    /// Archivos del grupo, ordenados por ruta. Se conserva el primero al marcar el resto.
    pub files: Vec<DupFile>,
}

impl DupGroup {
    /// Espacio que se liberaría conservando solo el primer archivo del grupo.
    pub fn recoverable(&self) -> u64 {
        self.files.iter().skip(1).map(|file| file.size).sum()
    }

    /// Texto del tamaño: `12,0 MiB cada uno`, o el rango si los tamaños difieren.
    pub fn size_label(&self) -> String {
        let min = self.files.iter().map(|f| f.size).min().unwrap_or(0);
        let max = self.files.iter().map(|f| f.size).max().unwrap_or(0);
        if min == max {
            format!("{} cada uno", format_size(min))
        } else {
            format!("de {} a {}", format_size(min), format_size(max))
        }
    }

    /// `true` si no todos los archivos del grupo tienen el mismo tamaño.
    pub fn sizes_differ(&self) -> bool {
        self.files.windows(2).any(|pair| pair[0].size != pair[1].size)
    }

    /// Cabecera del grupo `number` (base 1), común a la salida de texto y a la TUI.
    pub fn header(&self, number: usize) -> String {
        let what = match self.kind {
            DupKind::Exact => "archivos",
            DupKind::Equivalent => "archivos equivalentes (mismo contenido ZIP/EPUB)",
        };
        format!(
            "Grupo {number} · {} {what} · {} · recuperable {}",
            self.files.len(),
            self.size_label(),
            format_size(self.recoverable())
        )
    }
}

/// Estadísticas y resultados de una ejecución de [`find`].
#[derive(Clone, Debug, Default)]
pub struct DupReport {
    /// Grupos encontrados, del que más espacio recupera al que menos.
    pub groups: Vec<DupGroup>,
    /// Archivos visitados en el recorrido.
    pub scanned: usize,
    /// Archivos que superaron la fase de tamaño.
    pub by_size: usize,
    /// Archivos que superaron la fase de hash parcial.
    pub by_partial: usize,
    /// Hashes completos calculados leyendo el archivo.
    pub hashed: usize,
    /// Hashes completos reutilizados de la caché.
    pub cached: usize,
    /// Contenedores ZIP (EPUB, CBZ, ZIP) comparados también por contenido interno.
    pub archives: usize,
    /// Archivos que no se pudieron leer (en uso, permisos...).
    pub errors: usize,
    pub elapsed: Duration,
}

impl DupReport {
    /// Espacio que se liberaría conservando un solo ejemplar de cada grupo.
    pub fn recoverable(&self) -> u64 {
        self.groups.iter().map(DupGroup::recoverable).sum()
    }

    /// Número total de archivos que pertenecen a algún grupo.
    pub fn file_count(&self) -> usize {
        self.groups.iter().map(|group| group.files.len()).sum()
    }
}

/// Opciones del detector.
#[derive(Clone, Copy, Debug)]
pub struct DupOptions {
    /// Se ignoran los archivos menores que este tamaño.
    pub min_size: u64,
    pub walk: WalkOptions,
    /// `--exact`: comparar solo byte a byte, también los EPUB/ZIP.
    pub exact: bool,
}

/// Resultado de la fase 2 de un grupo de tamaño: cubos por hash parcial y errores.
type PartialBuckets = (u64, HashMap<Vec<u8>, Vec<FileMeta>>, usize);

/// Clave de la caché de hashes: `(ruta, tamaño, mtime_ns)`.
type HashCacheKey = (PathBuf, u64, i64);

/// Valor cacheado: `(hash_parcial, hash_completo)`.
type CachedHashes = (Vec<u8>, Vec<u8>);

/// Resultado de la fase 3: cubos por hash completo y contadores (calculados,
/// de la caché, errores).
type FullBuckets = (Vec<(Vec<u8>, Vec<FileMeta>)>, usize, usize, usize);

/// Conjunto de archivos que coinciden según un criterio, con su hash.
type HashGroup = (Vec<u8>, Vec<FileMeta>);

/// Archivo candidato con los metadatos necesarios para las tres fases.
#[derive(Clone, Debug)]
struct FileMeta {
    path: PathBuf,
    size: u64,
    mtime_ns: i64,
}

/// Ejecuta la detección sobre `root`. Si se pasa un índice, se usan y se guardan
/// los hashes cacheados.
pub fn find(root: &Path, opts: &DupOptions, index: Option<&Index>) -> Result<DupReport> {
    let start = Instant::now();
    let mut report = DupReport::default();

    let mut files = Vec::new();
    for item in walk_entries(root, opts.walk) {
        match item {
            Ok(entry) if !entry.is_dir && entry.size >= opts.min_size => {
                report.scanned += 1;
                files.push(FileMeta {
                    path: entry.path(),
                    size: entry.size,
                    mtime_ns: entry.mtime_ns,
                });
            }
            Ok(_) => {}
            Err(_) => report.errors += 1,
        }
    }

    // Contenedores ZIP: huella del contenido interno (solo se lee el directorio
    // central, al final del archivo). Hacen falta al menos dos para coincidir.
    let archive_groups = if opts.exact {
        Vec::new()
    } else {
        let candidates: Vec<&FileMeta> = files
            .iter()
            .filter(|file| archive::is_candidate(&file.path))
            .collect();
        if candidates.len() >= 2 {
            archive_groups(&candidates, &mut report)
        } else {
            Vec::new()
        }
    };

    // Coincidencias byte a byte (todos los archivos, contenedores incluidos, para
    // detectar también copias con otra extensión).
    let exact_groups = exact_groups(files, index, &mut report)?;

    report.groups = merge_groups(exact_groups, archive_groups);
    report.elapsed = start.elapsed();
    Ok(report)
}

/// Agrupa los contenedores ZIP por la huella de su contenido interno.
fn archive_groups(candidates: &[&FileMeta], report: &mut DupReport) -> Vec<HashGroup> {
    let fingerprints: Vec<(&FileMeta, std::io::Result<Option<Vec<u8>>>)> = candidates
        .par_iter()
        .map(|file| (*file, archive::fingerprint(&file.path)))
        .collect();
    let mut buckets: HashMap<Vec<u8>, Vec<FileMeta>> = HashMap::new();
    for (file, result) in fingerprints {
        match result {
            Ok(Some(fingerprint)) => {
                report.archives += 1;
                buckets.entry(fingerprint).or_default().push(file.clone());
            }
            // No es un ZIP reconocible: se compara solo byte a byte.
            Ok(None) => {}
            Err(_) => report.errors += 1,
        }
    }
    buckets
        .into_iter()
        .filter(|(_, files)| files.len() >= 2)
        .collect()
}

/// Pipeline de tres fases (tamaño → hash parcial → hash completo). Devuelve los
/// grupos de dos o más archivos idénticos con su hash BLAKE3 completo.
fn exact_groups(
    files: Vec<FileMeta>,
    index: Option<&Index>,
    report: &mut DupReport,
) -> Result<Vec<HashGroup>> {
    // ---- Fase 1: tamaño exacto ------------------------------------------------
    let mut by_size: HashMap<u64, Vec<FileMeta>> = HashMap::new();
    for file in files {
        by_size.entry(file.size).or_default().push(file);
    }
    let size_groups: Vec<(u64, Vec<FileMeta>)> = by_size
        .into_iter()
        .filter(|(_, files)| files.len() >= 2)
        .collect();
    report.by_size = size_groups.iter().map(|(_, files)| files.len()).sum();

    // ---- Fase 2: hash parcial (inicio + fin) ----------------------------------
    // Cada grupo de tamaño se procesa en paralelo; los hilos devuelven sus propios
    // contadores y se agregan después en el hilo principal.
    let phase2: Vec<PartialBuckets> = size_groups
        .par_iter()
        .map(|(size, files)| {
            let mut buckets: HashMap<Vec<u8>, Vec<FileMeta>> = HashMap::new();
            let mut errors = 0;
            for file in files {
                match partial_hash(&file.path, file.size) {
                    Ok(partial) => {
                        buckets.entry(partial).or_default().push(file.clone());
                    }
                    Err(_) => errors += 1,
                }
            }
            (*size, buckets, errors)
        })
        .collect();
    report.errors += phase2.iter().map(|(_, _, errors)| errors).sum::<usize>();
    let partial_groups: Vec<(u64, Vec<u8>, Vec<FileMeta>)> = phase2
        .into_iter()
        .flat_map(|(size, buckets, _)| {
            buckets
                .into_iter()
                .filter(|(_, files)| files.len() >= 2)
                .map(move |(partial, files)| (size, partial, files))
        })
        .collect();
    report.by_partial = partial_groups.iter().map(|(_, _, files)| files.len()).sum();

    // ---- Fase 3: hash BLAKE3 completo en paralelo (con caché) -----------------
    // La caché se lee en el hilo principal (una conexión SQLite no se comparte
    // entre hilos) y se pasa a los hilos como mapa de solo lectura.
    // La clave incluye la ruta para no mezclar dos archivos distintos que compartan
    // `(size, mtime_ns, partial)` (p. ej. creados en el mismo tick con mismo inicio/fin).
    let mut cache: HashMap<HashCacheKey, CachedHashes> = HashMap::new();
    if let Some(index) = index {
        for (size, _, files) in &partial_groups {
            for file in files {
                if let Some(hashes) = index.cached_hash(&file.path, *size, file.mtime_ns)? {
                    cache.insert((file.path.clone(), *size, file.mtime_ns), hashes);
                }
            }
        }
    }

    let phase3: Vec<FullBuckets> = partial_groups
        .par_iter()
        .map(|(_, partial, files)| {
            let mut buckets: Vec<(Vec<u8>, Vec<FileMeta>)> = Vec::new();
            let (mut hashed, mut cached, mut errors) = (0, 0, 0);
            for file in files {
                let full: Vec<u8> = match cache.get(&(file.path.clone(), file.size, file.mtime_ns))
                {
                    // Solo se reutiliza si el hash parcial actual coincide con el cacheado.
                    Some((cached_partial, full)) if cached_partial == partial => {
                        cached += 1;
                        full.clone()
                    }
                    _ => match full_hash(&file.path) {
                        Ok(full) => {
                            hashed += 1;
                            full
                        }
                        Err(_) => {
                            errors += 1;
                            continue;
                        }
                    },
                };
                match buckets.iter_mut().find(|(hash, _)| *hash == full) {
                    Some((_, bucket)) => bucket.push(file.clone()),
                    None => buckets.push((full, vec![file.clone()])),
                }
            }
            (buckets, hashed, cached, errors)
        })
        .collect();

    let mut groups = Vec::new();
    for ((size, partial, _), (buckets, hashed, cached, errors)) in partial_groups.iter().zip(phase3)
    {
        report.hashed += hashed;
        report.cached += cached;
        report.errors += errors;
        for (full, files) in buckets {
            if files.len() < 2 {
                continue;
            }
            if let Some(index) = index {
                for file in &files {
                    index.store_hash(&file.path, *size, file.mtime_ns, partial, &full)?;
                }
            }
            groups.push((full, files));
        }
    }
    Ok(groups)
}

/// Une los grupos exactos y los de contenido ZIP equivalente en componentes conexas
/// (unión-búsqueda sobre las rutas) y los ordena del que más espacio recupera al que menos.
fn merge_groups(exact: Vec<HashGroup>, archives: Vec<HashGroup>) -> Vec<DupGroup> {
    struct Node {
        file: FileMeta,
        parent: usize,
        exact: Option<usize>,
        archive: Option<usize>,
    }
    fn root(nodes: &mut [Node], mut i: usize) -> usize {
        while nodes[i].parent != i {
            nodes[i].parent = nodes[nodes[i].parent].parent; // compresión de caminos
            i = nodes[i].parent;
        }
        i
    }

    let mut nodes: Vec<Node> = Vec::new();
    let mut ids: HashMap<PathBuf, usize> = HashMap::new();
    let mut link = |nodes: &mut Vec<Node>, groups: &[HashGroup], is_exact: bool| {
        for (g, (_, files)) in groups.iter().enumerate() {
            let mut first = None;
            for file in files {
                let id = *ids.entry(file.path.clone()).or_insert_with(|| {
                    nodes.push(Node {
                        file: file.clone(),
                        parent: nodes.len(),
                        exact: None,
                        archive: None,
                    });
                    nodes.len() - 1
                });
                if is_exact {
                    nodes[id].exact = Some(g);
                } else {
                    nodes[id].archive = Some(g);
                }
                match first {
                    None => first = Some(id),
                    Some(first) => {
                        let (a, b) = (root(nodes, first), root(nodes, id));
                        if a != b {
                            nodes[b].parent = a;
                        }
                    }
                }
            }
        }
    };
    link(&mut nodes, &exact, true);
    link(&mut nodes, &archives, false);

    let mut components: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..nodes.len() {
        let r = root(&mut nodes, i);
        components.entry(r).or_default().push(i);
    }

    let mut groups: Vec<DupGroup> = components
        .into_values()
        .map(|members| {
            // Exacto si todos pertenecen al mismo grupo byte a byte.
            let first_exact = nodes[members[0]].exact;
            let (kind, hash) = match first_exact {
                Some(g) if members.iter().all(|&m| nodes[m].exact == Some(g)) => {
                    (DupKind::Exact, &exact[g].0)
                }
                // Si no, la conexión pasa por un grupo ZIP (como mucho hay uno por
                // componente: dos archivos idénticos tienen la misma huella).
                _ => {
                    let g = members
                        .iter()
                        .find_map(|&m| nodes[m].archive)
                        .expect("componente conexa sin grupo exacto ni ZIP");
                    (DupKind::Equivalent, &archives[g].0)
                }
            };
            let mut files: Vec<DupFile> = members
                .iter()
                .map(|&m| DupFile {
                    path: nodes[m].file.path.clone(),
                    size: nodes[m].file.size,
                })
                .collect();
            files.sort_by(|a, b| a.path.cmp(&b.path));
            DupGroup {
                kind,
                hash: to_hex(hash),
                files,
            }
        })
        .collect();
    // Del grupo que más espacio recupera al que menos; a igualdad, por ruta.
    groups.sort_by(|a, b| {
        b.recoverable()
            .cmp(&a.recoverable())
            .then_with(|| a.files.first().map(|f| &f.path).cmp(&b.files.first().map(|f| &f.path)))
    });
    groups
}

/// Hash BLAKE3 de los primeros y últimos [`PARTIAL_BYTES`] bytes; si el archivo
/// no supera el doble, se lee completo.
fn partial_hash(path: &Path, size: u64) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    if size <= PARTIAL_BYTES * 2 {
        let mut buffer = Vec::with_capacity(size as usize);
        file.read_to_end(&mut buffer)?;
        hasher.update(&buffer);
    } else {
        let mut head = vec![0u8; PARTIAL_BYTES as usize];
        file.read_exact(&mut head)?;
        hasher.update(&head);
        file.seek(SeekFrom::End(-(PARTIAL_BYTES as i64)))?;
        let mut tail = vec![0u8; PARTIAL_BYTES as usize];
        file.read_exact(&mut tail)?;
        hasher.update(&tail);
    }
    Ok(hasher.finalize().as_bytes().to_vec())
}

/// Hash BLAKE3 del archivo completo, leyendo por bloques.
fn full_hash(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().as_bytes().to_vec())
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Serialize)]
struct JsonGroup<'a> {
    grupo: usize,
    /// `identico` (byte a byte) o `equivalente` (mismo contenido ZIP/EPUB).
    tipo: &'static str,
    /// Tamaño del primer archivo (el que se conserva).
    tamano: u64,
    hash: &'a str,
    archivos: Vec<String>,
    /// Tamaño de cada archivo, en el mismo orden que `archivos`.
    tamanos: Vec<u64>,
    recuperable: u64,
}

#[derive(Serialize)]
struct JsonDup<'a> {
    raiz: String,
    total_grupos: usize,
    archivos_duplicados: usize,
    espacio_recuperable: u64,
    archivos_analizados: usize,
    hashes_calculados: usize,
    hashes_en_cache: usize,
    contenedores_zip_comparados: usize,
    errores: usize,
    duracion_ms: u128,
    grupos: Vec<JsonGroup<'a>>,
}

fn json_groups(report: &DupReport) -> Vec<JsonGroup<'_>> {
    report
        .groups
        .iter()
        .enumerate()
        .map(|(i, group)| JsonGroup {
            grupo: i + 1,
            tipo: group.kind.json_name(),
            tamano: group.files.first().map_or(0, |f| f.size),
            hash: &group.hash,
            archivos: group
                .files
                .iter()
                .map(|f| f.path.display().to_string())
                .collect(),
            tamanos: group.files.iter().map(|f| f.size).collect(),
            recuperable: group.recoverable(),
        })
        .collect()
}

fn json_document<'a>(report: &'a DupReport, root: &Path) -> JsonDup<'a> {
    JsonDup {
        raiz: root.display().to_string(),
        total_grupos: report.groups.len(),
        archivos_duplicados: report.file_count(),
        espacio_recuperable: report.recoverable(),
        archivos_analizados: report.scanned,
        hashes_calculados: report.hashed,
        hashes_en_cache: report.cached,
        contenedores_zip_comparados: report.archives,
        errores: report.errors,
        duracion_ms: report.elapsed.as_millis(),
        grupos: json_groups(report),
    }
}

/// Documento JSON del informe (también es el formato de `--export json`).
pub fn to_json(report: &DupReport, root: &Path) -> Result<String> {
    serde_json::to_string_pretty(&json_document(report, root)).map_err(Into::into)
}

/// Contenido CSV del informe: una fila por archivo duplicado. La columna `tipo`
/// (`identico` / `equivalente`) va al final para no desplazar las anteriores.
pub fn to_csv(report: &DupReport) -> String {
    let mut out = String::from("grupo,hash,tamano,ruta,tipo\n");
    for (i, group) in report.groups.iter().enumerate() {
        for file in &group.files {
            out.push_str(&format!(
                "{},{},{},{},{}\n",
                i + 1,
                group.hash,
                file.size,
                csv_field(&file.path.display().to_string()),
                group.kind.json_name()
            ));
        }
    }
    out
}

/// Entrecomilla un campo CSV si contiene comas, comillas o saltos de línea.
fn csv_field(text: &str) -> String {
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

/// Escribe el informe en el archivo indicado o en la salida estándar.
pub fn export(
    report: &DupReport,
    root: &Path,
    format: ExportFormat,
    out: Option<&Path>,
) -> Result<()> {
    let content = match format {
        ExportFormat::Json => to_json(report, root)?,
        ExportFormat::Csv => to_csv(report),
    };
    match out {
        Some(path) => {
            std::fs::write(path, content)
                .with_context(|| format!("no se pudo escribir {}", path.display()))?;
            Ok(())
        }
        None => {
            print!("{content}");
            Ok(())
        }
    }
}

/// Imprime el informe por la salida estándar: JSON, solo rutas o grupos formateados.
pub fn print_report(report: &DupReport, root: &Path, opts: &PrintOptions) -> Result<()> {
    use std::io::Write;

    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    if opts.json {
        writeln!(out, "{}", to_json(report, root)?)?;
        return Ok(());
    }
    if opts.paths_only {
        for group in &report.groups {
            for file in &group.files {
                writeln!(out, "{}", file.path.display())?;
            }
        }
        return Ok(());
    }

    for (i, group) in report.groups.iter().enumerate() {
        writeln!(
            out,
            "{}",
            crate::output::TextKind::Header.apply(&group.header(i + 1), opts.color)
        )?;
        let mut detail = format!("{}:{}", group.kind.hash_label(), group.hash);
        if group.kind == DupKind::Equivalent {
            detail.push_str(
                " · mismo contenido interno; difieren solo metadatos (fechas, compresión, marcadores de lectura)",
            );
        }
        writeln!(
            out,
            "  {}",
            crate::output::TextKind::Dim.apply(&detail, opts.color)
        )?;
        let show_sizes = group.sizes_differ();
        for file in &group.files {
            let shown = crate::search::relative_display(root, &file.path);
            let mut line = String::from("    ");
            line.push_str(&crate::output::TextKind::File.apply(&shown, opts.color));
            if show_sizes {
                line.push_str(&crate::output::TextKind::Dim.apply(
                    &format!("  ({})", format_size(file.size)),
                    opts.color,
                ));
            }
            if let Some(target) = opts.links {
                let (url, label) = link_for(&file.path, target);
                let label = crate::output::TextKind::Dim.apply(label, opts.color);
                line.push_str("  ");
                line.push_str(&crate::links::osc8(&url, &label));
            }
            writeln!(out, "{line}")?;
        }
        writeln!(out)?;
    }

    writeln!(
        out,
        "{}",
        crate::output::TextKind::Header.apply(
            &format!(
                "{} grupos · {} archivos duplicados · {} recuperables",
                report.groups.len(),
                report.file_count(),
                format_size(report.recoverable())
            ),
            opts.color
        )
    )?;
    let archives = if report.archives > 0 {
        format!(" · {} EPUB/ZIP comparados por contenido", report.archives)
    } else {
        String::new()
    };
    writeln!(
        out,
        "{}",
        crate::output::TextKind::Dim.apply(
            &format!(
                "{} archivos analizados · {} hashes calculados · {} de la caché{archives} · {:.1?}",
                report.scanned, report.hashed, report.cached, report.elapsed
            ),
            opts.color
        )
    )?;
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPTS: DupOptions = DupOptions {
        min_size: 1,
        walk: WalkOptions {
            all: true,
            no_ignore: true,
        },
        exact: false,
    };

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bfind-dup-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        dir
    }

    #[test]
    fn agrupa_por_contenido_aunque_cambie_el_nombre() {
        let root = temp_root("contenido");
        std::fs::write(root.join("foto-a.jpg"), b"mismos bytes").unwrap();
        std::fs::write(
            root.join("sub").join("copia renombrada.dat"),
            b"mismos bytes",
        )
        .unwrap();
        std::fs::write(root.join("distinto.jpg"), b"otros bytes").unwrap();

        let report = find(&root, &OPTS, None).unwrap();
        assert_eq!(report.groups.len(), 1);
        assert_eq!(report.groups[0].files.len(), 2);
        assert_eq!(report.groups[0].kind, DupKind::Exact);
        const CONTENIDO: &[u8] = b"mismos bytes";
        assert!(report.groups[0].files.iter().all(|f| f.size == CONTENIDO.len() as u64));
        assert_eq!(report.recoverable(), CONTENIDO.len() as u64);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mismo_tamano_y_distinto_contenido_no_es_duplicado() {
        let root = temp_root("mismo-tamano");
        std::fs::write(root.join("a.bin"), b"AAAA").unwrap();
        std::fs::write(root.join("b.bin"), b"BBBB").unwrap();
        let report = find(&root, &OPTS, None).unwrap();
        assert!(report.groups.is_empty());
        assert_eq!(report.by_size, 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn epub_con_marcadores_de_calibre_es_equivalente() {
        use crate::archive::test_support::build_zip;
        let root = temp_root("epub");
        let mimetype: &[u8] = b"application/epub+zip";
        let capitulo: &[u8] = b"<html><body><p>Capitulo 1</p></body></html>";
        // Abierto en Calibre en dos momentos distintos: el marcador difiere (y la
        // longitud del texto también, así que los tamaños no coinciden).
        let leido_1 = build_zip(
            &[("mimetype", mimetype), ("OEBPS/c1.xhtml", capitulo), ("META-INF/calibre_bookmarks.txt", b"ts=17:01:44")],
            0x6000,
            b"",
        );
        let leido_2 = build_zip(
            &[("mimetype", mimetype), ("OEBPS/c1.xhtml", capitulo), ("META-INF/calibre_bookmarks.txt", b"ts=17:01:58.389")],
            0x6001,
            b"",
        );
        let otro_libro = build_zip(&[("mimetype", mimetype), ("OEBPS/c1.xhtml", b"<p>Otro</p>")], 0, b"");
        std::fs::write(root.join("Libro.epub"), &leido_1).unwrap();
        std::fs::write(root.join("Libro in Python.epub"), &leido_2).unwrap();
        // Copia exacta con otra extensión: se une al grupo por el hash completo.
        std::fs::write(root.join("sub").join("Libro.epub.bak"), &leido_1).unwrap();
        std::fs::write(root.join("Otro.epub"), &otro_libro).unwrap();

        let report = find(&root, &OPTS, None).unwrap();
        assert_eq!(report.groups.len(), 1, "{:?}", report.groups);
        let group = &report.groups[0];
        assert_eq!(group.kind, DupKind::Equivalent);
        assert_eq!(group.files.len(), 3);
        assert!(group.sizes_differ());
        assert_eq!(report.archives, 3);
        assert_eq!(group.recoverable(), group.files[1].size + group.files[2].size);

        // Con --exact solo queda la copia byte a byte.
        let exact = find(&root, &DupOptions { exact: true, ..OPTS }, None).unwrap();
        assert_eq!(exact.groups.len(), 1);
        assert_eq!(exact.groups[0].kind, DupKind::Exact);
        assert_eq!(exact.groups[0].files.len(), 2);
        assert_eq!(exact.archives, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn epub_identicos_siguen_siendo_exactos() {
        use crate::archive::test_support::build_zip;
        let root = temp_root("epub-identicos");
        let zip = build_zip(&[("OEBPS/c1.xhtml", b"<p>Hola</p>")], 0, b"");
        std::fs::write(root.join("a.epub"), &zip).unwrap();
        std::fs::write(root.join("b.epub"), &zip).unwrap();
        let report = find(&root, &OPTS, None).unwrap();
        assert_eq!(report.groups.len(), 1);
        assert_eq!(report.groups[0].kind, DupKind::Exact);
        assert_eq!(report.groups[0].hash.len(), 64);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn csv_y_campos_con_comas() {
        assert_eq!(csv_field("plain"), "plain");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
    }
}
