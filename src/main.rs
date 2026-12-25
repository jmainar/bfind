//! `bfind` — buscador de archivos con índice SQLite, enlaces al explorador de
//! archivos y detección de duplicados por contenido.
//!
//! Este módulo coordina el resto: interpreta la línea de órdenes, decide si los
//! resultados salen del índice o de un recorrido en vivo, y reparte los subcomandos.

mod archive;
mod cli;
mod duplicates;
mod ignore_rules;
mod index;
mod links;
mod normalize;
mod output;
mod protocol;
mod search;
mod tui;

use std::io::{IsTerminal, stderr, stdout};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;

use cli::{Cli, Commands};
use duplicates::DupOptions;
use ignore_rules::{WalkOptions, walk_entries};
use index::{Index, UpdateStats};
use links::LinkMode;
use output::{PrintOptions, TextKind};
use search::{Entry, Filters, Matcher};

fn main() {
    if let Err(err) = run() {
        eprintln!(
            "{} {err:#}",
            TextKind::Match.apply("bfind:", stderr().is_terminal())
        );
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    // Invocado por el sistema al pulsar un hipervínculo `bfind://` (la URL llega
    // como único argumento, sin subcomando).
    if let Some(url) = cli::protocol_launch() {
        return protocol::reveal_from_url(&url);
    }
    let cli = Cli::parse();
    match cli.command {
        Some(command) => run_command(command),
        None => run_search(&cli),
    }
}

/// Habilita el procesamiento de secuencias ANSI en consolas antiguas de Windows
/// (`conhost`); Windows Terminal y los terminales de Unix ya lo traen activado.
#[cfg(windows)]
fn enable_vt_processing() {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle, STD_OUTPUT_HANDLE,
        SetConsoleMode,
    };
    // SAFETY: llamadas sin estado sobre el identificador estándar de salida; los
    // punteros apuntan a una variable local viva.
    unsafe {
        let handle = GetStdHandle(STD_OUTPUT_HANDLE);
        if handle == INVALID_HANDLE_VALUE {
            return;
        }
        let mut mode = 0;
        if GetConsoleMode(handle, &mut mode) != 0 {
            SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
        }
    }
}

#[cfg(not(windows))]
fn enable_vt_processing() {}

/// Prepara la consola para emitir colores.
fn enable_ansi_if_needed(color: bool) {
    if color {
        crossterm::style::force_color_output(true);
        enable_vt_processing();
    }
}

/// `false` si se pidió `--no-color`, la salida no es un terminal o existe `NO_COLOR`.
fn colors_enabled(no_color: bool) -> bool {
    !no_color && stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

/// Resuelve el directorio de trabajo a su forma canónica y comprueba que existe.
fn resolve_root(path: Option<PathBuf>) -> Result<PathBuf> {
    let path = path.unwrap_or_else(|| PathBuf::from("."));
    if !path.is_dir() {
        bail!(
            "el directorio no existe o no es una carpeta: {}",
            path.display()
        );
    }
    dunce::canonicalize(&path).with_context(|| format!("no se pudo acceder a {}", path.display()))
}

/// Obtiene las entradas de `root`: desde el índice (creándolo o actualizándolo de
/// forma incremental) o recorriendo el disco en vivo.
fn load_entries(
    root: &Path,
    cli: &Cli,
    walk: WalkOptions,
    needle: Option<&str>,
) -> Result<Vec<Entry>> {
    if !walk.uses_index() || cli.no_index {
        // `--all` / `--no-ignore` incluyen archivos que el índice nunca guarda, y
        // `--no-index` exige no tocar la base de datos: en ambos casos, recorrido en vivo.
        return walk_entries(root, walk)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|(path, err)| anyhow!("no se pudo leer {}: {err}", path.display()));
    }

    let index = Index::open()?;
    let stats = index.update_root(root, walk, cli.reindex)?;
    if stderr().is_terminal() {
        eprintln!("{}", TextKind::Dim.apply(&describe_update(&stats), true));
    }
    index.entries_for(root, needle)
}

fn describe_update(stats: &UpdateStats) -> String {
    let kind = if stats.full {
        "índice creado"
    } else {
        "índice actualizado"
    };
    let errors = if stats.errors > 0 {
        format!(", {} sin permiso", stats.errors)
    } else {
        String::new()
    };
    format!(
        "{kind}: {} entradas (+{} nuevas o cambiadas, −{} eliminadas{errors}) · {:.2?}",
        stats.entries, stats.changed, stats.removed, stats.elapsed
    )
}

fn build_filters(cli: &Cli) -> Result<Filters> {
    Ok(Filters {
        exts: cli.ext.as_deref().map(search::parse_extensions),
        min_size: cli
            .min_size
            .as_deref()
            .map(search::parse_size)
            .transpose()?,
        max_size: cli
            .max_size
            .as_deref()
            .map(search::parse_size)
            .transpose()?,
        modified: cli
            .modified
            .as_deref()
            .map(search::parse_modified)
            .transpose()?,
    })
}

/// `bfind [CONSULTA] [RUTA]` (sin subcomando): búsqueda de archivos.
fn run_search(cli: &Cli) -> Result<()> {
    let (query, path) = cli.resolve_location();
    let root = resolve_root(path)?;
    let query = query.unwrap_or_default();

    let matcher = Matcher::new(&query, cli.case_sensitive, cli.regex)?;
    let filters = build_filters(cli)?;
    let entries = load_entries(&root, cli, cli.walk_options(), matcher.plain_needle())?;

    if cli.interactive {
        let actions = tui::run_search(&root, entries, &filters, cli.case_sensitive, cli.regex)?;
        for action in actions {
            println!("{action}");
        }
        return Ok(());
    }

    let mut hits = search::run(&entries, &matcher, &filters);
    if let Some(limit) = cli.limit {
        hits.truncate(limit);
    }

    let plain = cli.json || cli.paths_only;
    let links = if plain || cli.no_links {
        None
    } else {
        cli.links.resolve(stdout().is_terminal())
    };
    let color = colors_enabled(cli.no_color) && !plain;
    enable_ansi_if_needed(color);
    output::print_hits(
        &hits,
        &root,
        &query,
        &PrintOptions {
            color,
            links,
            json: cli.json,
            paths_only: cli.paths_only,
        },
    )
}

fn run_command(command: Commands) -> Result<()> {
    match command {
        Commands::Index {
            path,
            status,
            prune,
        } => run_index(path, status, prune),
        Commands::Dup { .. } => run_dup(command),
        Commands::InstallProtocol { exe } => protocol::install(exe),
        Commands::UninstallProtocol => protocol::uninstall(),
        Commands::Reveal { url } => protocol::reveal_from_url(&url),
    }
}

/// `bfind index [RUTA] | --status | --prune`.
fn run_index(path: Option<PathBuf>, status: bool, prune: bool) -> Result<()> {
    let index = Index::open()?;

    if status {
        println!("Base de datos: {}", index::db_path()?.display());
        let roots = index.roots()?;
        if roots.is_empty() {
            println!("No hay ninguna raíz indexada todavía.");
            println!("La primera búsqueda en un directorio lo indexa automáticamente.");
            return Ok(());
        }
        println!("Raíces indexadas:");
        for root in roots {
            println!(
                "  {}  ·  {} entradas  ·  {}",
                root.path.display(),
                root.entries,
                root.last_indexed.unwrap_or_else(|| "nunca".to_string())
            );
        }
        return Ok(());
    }

    if prune {
        let removed = index.prune()?;
        match removed {
            0 => println!("No había raíces obsoletas; el índice ya está limpio."),
            n => println!("Eliminadas {n} raíces de directorios que ya no existen."),
        }
        return Ok(());
    }

    let root = resolve_root(path)?;
    let start = Instant::now();
    let stats = index.update_root(&root, WalkOptions::default(), false)?;
    println!(
        "{} en {} · {} entradas (+{} nuevas o cambiadas, −{} eliminadas) · {:.2?}",
        if stats.full {
            "Índice creado"
        } else {
            "Índice actualizado"
        },
        root.display(),
        stats.entries,
        stats.changed,
        stats.removed,
        start.elapsed()
    );
    Ok(())
}

/// `bfind dup [RUTA]`: duplicados por contenido.
fn run_dup(command: Commands) -> Result<()> {
    let Commands::Dup {
        path,
        min_size,
        interactive,
        exact,
        json,
        export,
        out,
        all,
        no_ignore,
        no_color,
        no_links,
        paths_only,
    } = command
    else {
        bail!("subcomando inesperado");
    };

    let root = resolve_root(path)?;
    // Por defecto se ignoran los archivos vacíos: siempre «coinciden» y no ocupan espacio.
    let min_size = match min_size {
        Some(spec) => search::parse_size(&spec)?,
        None => 1,
    };
    let walk = WalkOptions { all, no_ignore };
    // La caché de hashes es opcional: si la base de datos no está disponible se
    // sigue calculando todo desde cero.
    let index = Index::open().ok();
    let report = duplicates::find(
        &root,
        &DupOptions {
            min_size,
            walk,
            exact,
        },
        index.as_ref(),
    )?;

    if let Some(format) = export {
        return duplicates::export(&report, &root, format, out.as_deref());
    }
    if interactive {
        let trashed = tui::run_duplicates(&root, &report.groups)?;
        if trashed.is_empty() {
            println!("No se envió ningún archivo a la papelera.");
        } else {
            println!("Enviados a la papelera del sistema ({}):", trashed.len());
            for path in &trashed {
                println!("  {}", path.display());
            }
        }
        return Ok(());
    }

    let plain = json || paths_only;
    let links = if plain || no_links {
        None
    } else {
        LinkMode::Auto.resolve(stdout().is_terminal())
    };
    let color = colors_enabled(no_color) && !plain;
    enable_ansi_if_needed(color);
    duplicates::print_report(
        &report,
        &root,
        &PrintOptions {
            color,
            links,
            json,
            paths_only,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn un_directorio_inexistente_es_un_error_claro() {
        let err = resolve_root(Some(PathBuf::from("directorio-que-no-existe-9f3a"))).unwrap_err();
        assert!(err.to_string().contains("no existe"));
    }

    #[test]
    fn el_directorio_actual_se_resuelve_a_una_ruta_absoluta() {
        let root = resolve_root(None).unwrap();
        assert!(root.is_absolute());
    }
}
