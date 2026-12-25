//! Reglas de qué archivos y carpetas se ignoran durante el recorrido.
//!
//! Por defecto se combinan dos fuentes:
//! 1. Reglas `.gitignore` / `.ignore` (globales, de repositorio y de directorios padre),
//!    mediante el crate `ignore`, además de los archivos ocultos.
//! 2. Una lista de "carpetas ruidosas" (`node_modules`, `target`, `.git`...), que son
//!    casi nunca de interés y suelen contener decenas de miles de archivos.
//!
//! El flag `--no-ignore` desactiva (1) y `--all` desactiva ambas.

use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ignore::WalkBuilder;

use crate::search::Entry;

/// Opciones de recorrido compartidas por la búsqueda, el índice y el detector de duplicados.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WalkOptions {
    /// `--all`: no ignorar nada (ni ocultos, ni `.gitignore`, ni carpetas ruidosas).
    pub all: bool,
    /// `--no-ignore`: no aplicar reglas `.gitignore` / `.ignore`.
    pub no_ignore: bool,
}

impl WalkOptions {
    /// Indica si estas reglas son las mismas que usa el índice persistente. Si no lo son,
    /// la búsqueda debe hacerse en vivo (recorriendo el disco) porque el índice no contiene
    /// los archivos que esas reglas excluyen.
    pub fn uses_index(&self) -> bool {
        !self.all && !self.no_ignore
    }
}

/// Carpetas que se omiten por defecto. La comparación se hace en minúsculas.
pub const NOISY_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "bower_components",
    "target",
    "dist",
    "build",
    "out",
    "bin",
    "obj",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".venv",
    "venv",
    ".env",
    "env",
    ".idea",
    ".vscode",
    ".vs",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".turbo",
    ".cache",
    ".parcel-cache",
    "cmake-build-debug",
    "cmake-build-release",
    "DerivedData",
    ".terraform",
    ".dart_tool",
    ".gradle",
    ".mvn",
    "Pods",
    "Packages",
    "Library",
    "$RECYCLE.BIN",
    "System Volume Information",
];

/// `true` si el nombre de la carpeta está en la lista de ruidosas.
pub fn is_noisy_dir(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    NOISY_DIRS.iter().any(|n| *n == lower)
}

/// Configura un recorrido de `root` según las opciones indicadas.
pub fn walker(root: &Path, opts: WalkOptions) -> WalkBuilder {
    let respect_rules = !opts.no_ignore && !opts.all;
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(!opts.all)
        .ignore(respect_rules)
        .git_ignore(respect_rules)
        .git_global(respect_rules)
        .git_exclude(respect_rules)
        // Aplica también los `.gitignore` de los directorios padre, y respeta los
        // `.gitignore` incluso fuera de un repositorio git.
        .parents(respect_rules)
        .require_git(false)
        // No seguir enlaces simbólicos: evita bucles y duplicados.
        .follow_links(false)
        .skip_stdout(true);

    if !opts.all {
        builder.filter_entry(|entry| {
            !entry.file_type().is_some_and(|t| t.is_dir())
                || !entry.file_name().to_str().is_some_and(is_noisy_dir)
        });
    }
    builder
}

/// Recorre `root` (ya canónico) y produce una [`Entry`] por cada archivo o carpeta,
/// excluyendo la propia raíz. Los errores de acceso individual se devuelven como `Err`.
pub fn walk_entries(
    root: &Path,
    opts: WalkOptions,
) -> impl Iterator<Item = Result<Entry, (PathBuf, io::Error)>> {
    walker(root, opts)
        .build()
        .filter_map(move |item| match item {
            Ok(dir_entry) => {
                let full = dir_entry.path().to_path_buf();
                let rel = match full.strip_prefix(root) {
                    Ok(rel) => rel.to_path_buf(),
                    Err(_) => return Some(Err((full, io::Error::other("ruta fuera de la raíz")))),
                };
                if rel.as_os_str().is_empty() {
                    return None; // la propia raíz
                }
                let meta = match dir_entry.metadata() {
                    Ok(meta) => meta,
                    Err(err) => {
                        let err = io::Error::other(err.to_string());
                        return Some(Err((full, err)));
                    }
                };
                let is_dir = meta.is_dir();
                let size = if is_dir { 0 } else { meta.len() };
                let name = rel
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                Some(Ok(Entry {
                    root: root.to_path_buf(),
                    rel,
                    name,
                    is_dir,
                    size,
                    mtime_ns: mtime_ns(meta.modified().ok()),
                }))
            }
            // Los errores sobre la raíz (p. ej. permisos) sí se propagan; los de
            // entradas interiores (archivo borrado a mitad de recorrido, etc.) se omiten.
            // A profundidad 0 la ruta afectada es la propia raíz.
            Err(err) if err.depth() == Some(0) => err
                .into_io_error()
                .map(|io_err| Err((root.to_path_buf(), io_err))),
            Err(_) => None,
        })
}

/// Convierte un instante de modificación a nanosegundos desde la época Unix.
pub fn mtime_ns(time: Option<SystemTime>) -> i64 {
    match time {
        Some(time) => match time.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(dur) => dur.as_nanos().min(i64::MAX as u128) as i64,
            Err(_) => 0,
        },
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detecta_carpetas_ruidosas() {
        assert!(is_noisy_dir("node_modules"));
        assert!(is_noisy_dir("Target"));
        assert!(is_noisy_dir(".GIT"));
        assert!(!is_noisy_dir("src"));
        assert!(!is_noisy_dir("environment"));
    }

    #[test]
    fn solo_las_reglas_por_defecto_usan_el_indice() {
        assert!(WalkOptions::default().uses_index());
        assert!(
            !WalkOptions {
                all: true,
                no_ignore: false
            }
            .uses_index()
        );
        assert!(
            !WalkOptions {
                all: false,
                no_ignore: true
            }
            .uses_index()
        );
    }
}
