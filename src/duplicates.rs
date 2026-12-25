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
//! El resultado se agrupa por hash completo: archivos con distinto nombre pero
//! idéntico contenido aparecen en el mismo grupo.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::Serialize;

use crate::cli::ExportFormat;
use crate::ignore_rules::{WalkOptions, walk_entries};
use crate::index::Index;
use crate::links::link_for;
use crate::output::{PrintOptions, format_size};

/// Bytes leídos al inicio y al final de cada archivo en la fase de hash parcial.
pub const PARTIAL_BYTES: u64 = 64 * 1024;

/// Un grupo de archivos con contenido idéntico.
#[derive(Clone, Debug)]
pub struct DupGroup {
    /// Tamaño de cada archivo, en bytes.
    pub size: u64,
    /// Hash BLAKE3 completo, en hexadecimal.
    pub hash: String,
    /// Archivos del grupo, ordenados por ruta.
    pub files: Vec<PathBuf>,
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
    /// Archivos que no se pudieron leer (en uso, permisos...).
    pub errors: usize,
    pub elapsed: Duration,
}

impl DupReport {
    /// Espacio que se liberaría conservando un solo ejemplar de cada grupo.
    pub fn recoverable(&self) -> u64 {
        self.groups
            .iter()
            .map(|group| group.size * (group.files.len() as u64 - 1))
            .sum()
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

/// Archivo candidato con los metadatos necesarios para las tres fases.
#[derive(Clone, Debug)]
struct FileMeta {
    path: PathBuf,
    size: u64,
    mtime_ns: i64,
}

/// Ejecuta el pipeline de tres fases sobre `root`. Si se pasa un índice, se usan
/// y se guardan los hashes cacheados.
pub fn find(root: &Path, opts: &DupOptions, index: Option<&Index>) -> Result<DupReport> {
    let start = Instant::now();
    let mut report = DupReport::default();

    // ---- Fase 1: tamaño exacto ------------------------------------------------
    let mut by_size: HashMap<u64, Vec<FileMeta>> = HashMap::new();
    for item in walk_entries(root, opts.walk) {
        match item {
            Ok(entry) if !entry.is_dir && entry.size >= opts.min_size => {
                report.scanned += 1;
                by_size.entry(entry.size).or_default().push(FileMeta {
                    path: entry.path(),
                    size: entry.size,
                    mtime_ns: entry.mtime_ns,
                });
            }
            Ok(_) => {}
            Err(_) => report.errors += 1,
        }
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
            let mut files: Vec<PathBuf> = files.into_iter().map(|file| file.path).collect();
            files.sort();
            groups.push(DupGroup {
                size: *size,
                hash: to_hex(&full),
                files,
            });
        }
    }
    // Del grupo que más espacio recupera al que menos; a igualdad, por ruta.
    let weight = |group: &DupGroup| group.size * (group.files.len() as u64 - 1);
    groups.sort_by(|a, b| {
        weight(b)
            .cmp(&weight(a))
            .then_with(|| a.files.cmp(&b.files))
    });
    report.groups = groups;
    report.elapsed = start.elapsed();
    Ok(report)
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
    tamano: u64,
    hash: &'a str,
    archivos: Vec<String>,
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
            tamano: group.size,
            hash: &group.hash,
            archivos: group
                .files
                .iter()
                .map(|p| p.display().to_string())
                .collect(),
            recuperable: group.size * (group.files.len() as u64 - 1),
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
        errores: report.errors,
        duracion_ms: report.elapsed.as_millis(),
        grupos: json_groups(report),
    }
}

/// Documento JSON del informe (también es el formato de `--export json`).
pub fn to_json(report: &DupReport, root: &Path) -> Result<String> {
    serde_json::to_string_pretty(&json_document(report, root)).map_err(Into::into)
}

/// Contenido CSV del informe: una fila por archivo duplicado.
pub fn to_csv(report: &DupReport) -> String {
    let mut out = String::from("grupo,hash,tamano,ruta\n");
    for (i, group) in report.groups.iter().enumerate() {
        for file in &group.files {
            out.push_str(&format!(
                "{},{},{},{}\n",
                i + 1,
                group.hash,
                group.size,
                csv_field(&file.display().to_string())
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
                writeln!(out, "{}", file.display())?;
            }
        }
        return Ok(());
    }

    for (i, group) in report.groups.iter().enumerate() {
        let recoverable = group.size * (group.files.len() as u64 - 1);
        let header = format!(
            "Grupo {} · {} archivos · {} cada uno · recuperable {}",
            i + 1,
            group.files.len(),
            format_size(group.size),
            format_size(recoverable)
        );
        writeln!(
            out,
            "{}",
            crate::output::TextKind::Header.apply(&header, opts.color)
        )?;
        writeln!(
            out,
            "  {}",
            crate::output::TextKind::Dim.apply(&format!("blake3:{}", group.hash), opts.color)
        )?;
        for file in &group.files {
            let shown = crate::search::relative_display(root, file);
            let mut line = String::from("    ");
            line.push_str(&crate::output::TextKind::File.apply(&shown, opts.color));
            if let Some(target) = opts.links {
                let (url, label) = link_for(file, target);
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
    writeln!(
        out,
        "{}",
        crate::output::TextKind::Dim.apply(
            &format!(
                "{} archivos analizados · {} hashes calculados · {} de la caché · {:.1?}",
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

        let report = find(
            &root,
            &DupOptions {
                min_size: 1,
                walk: WalkOptions {
                    all: true,
                    no_ignore: true,
                },
            },
            None,
        )
        .unwrap();
        assert_eq!(report.groups.len(), 1);
        assert_eq!(report.groups[0].files.len(), 2);
        const CONTENIDO: &[u8] = b"mismos bytes";
        assert_eq!(report.groups[0].size, CONTENIDO.len() as u64);
        assert_eq!(report.recoverable(), CONTENIDO.len() as u64);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mismo_tamano_y_distinto_contenido_no_es_duplicado() {
        let root = temp_root("mismo-tamano");
        std::fs::write(root.join("a.bin"), b"AAAA").unwrap();
        std::fs::write(root.join("b.bin"), b"BBBB").unwrap();
        let report = find(
            &root,
            &DupOptions {
                min_size: 1,
                walk: WalkOptions {
                    all: true,
                    no_ignore: true,
                },
            },
            None,
        )
        .unwrap();
        assert!(report.groups.is_empty());
        assert_eq!(report.by_size, 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn csv_y_campos_con_comas() {
        assert_eq!(csv_field("plain"), "plain");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
    }
}
