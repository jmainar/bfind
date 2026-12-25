//! Definición de la interfaz de línea de órdenes (`clap` derive).
//!
//! El texto de ayuda (incluidos los ejemplos) se mantiene en español.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use crate::links::LinkMode;

const EJEMPLOS: &str = "\
EJEMPLOS:
  bfind                                   Lista todo el directorio actual (crea o actualiza el índice)
  bfind informatica                       «informatica» sin importar tildes ni mayúsculas: Informática.md, INFORMATICA/
  bfind -s Main                           Sensible a mayúsculas: encuentra Main.rs pero no main.rs
  bfind -r '^IMG_\\d{4}\\.jpg$'             Expresión regular sobre el nombre del archivo
  bfind '' src --ext rs,toml              Todos los .rs y .toml de src (consulta vacía = listar)
  bfind video --min-size 100MB --modified 7d    Vídeos de más de 100 MB modificados esta semana
  bfind log --max-size 1KB --modified '>2025-01-01'
  bfind -i                                Modo interactivo: filtrar en vivo, revelar, renombrar, papelera
  bfind --no-index                        Sin usar el índice (recorrido del disco en vivo)
  bfind --reindex                         Reconstruye desde cero el índice del directorio actual
  bfind --all cache                       Incluye ocultos, archivos ignorados y carpetas ruidosas
  bfind fotos --json > resultados.json    Salida JSON (sin colores ni enlaces)
  bfind fotos --paths-only                Solo rutas, una por línea (para tuberías)
  bfind index --status                    Raíces indexadas, nº de entradas y última actualización
  bfind index --prune                     Borra del índice las raíces que ya no existen
  bfind dup                               Duplicados del directorio actual, agrupados por contenido
  bfind dup ~/Descargas --min-size 10MB --export json --out dups.json
  bfind dup -i                            Seleccionar duplicados y enviarlos a la papelera
  bfind install-protocol                  Registra bfind:// para que los enlaces «revelar» funcionen
  bfind reveal 'bfind://reveal?path=%2Ftmp%2Farchivo.txt'";

const ACERCA_DE: &str = "\
bfind — búsqueda de archivos rápida con índice persistente, enlaces al explorador de
archivos y detección de duplicados por contenido.

La búsqueda por defecto encuentra una subcadena en el NOMBRE de archivos y carpetas,
sin distinguir mayúsculas ni tildes («informatica» encuentra «Informática»). La primera
búsqueda en un directorio lo indexa automáticamente en una base SQLite local y las
siguientes actualizan el índice de forma incremental. Se ignoran por defecto los
archivos ocultos, las reglas .gitignore/.ignore y las carpetas ruidosas (node_modules,
target, .git...).

Junto a cada archivo se muestra su tamaño legible entre corchetes (por ejemplo
[1,5 KB], con unidades B/KB/MB/GB/TB); las carpetas no lo muestran.

En un terminal, cada resultado lleva a la derecha un hipervínculo que abre el
explorador de archivos con el archivo seleccionado (protocolo bfind://, o la carpeta
contenedora con file:/// si el protocolo no está instalado).";

/// Argumentos de la línea de órdenes.
#[derive(Parser, Debug)]
#[command(
    name = "bfind",
    version,
    about = "Buscador de archivos rápido con índice SQLite, enlaces al explorador y detección de duplicados",
    long_about = ACERCA_DE,
    after_help = format!("\n{EJEMPLOS}"),
    disable_help_subcommand = true,
    disable_help_flag = true,
    disable_version_flag = true,
    subcommand_negates_reqs = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,

    /// Texto a buscar en el nombre de archivos y carpetas.
    ///
    /// Por defecto es una subcadena insensible a mayúsculas y tildes. Con la consulta
    /// vacía (`bfind ''`) se listan todas las entradas, útil junto a los filtros.
    pub query: Option<String>,

    /// Directorio donde buscar (por defecto: el directorio actual `.`).
    pub path: Option<PathBuf>,

    /// Distingue mayúsculas de minúsculas.
    #[arg(short = 's', long)]
    pub case_sensitive: bool,

    /// Interpreta la consulta como expresión regular (sintaxis de Rust regex; sin «lookaround»).
    #[arg(short, long)]
    pub regex: bool,

    /// No ignorar nada: incluye ocultos, archivos excluidos por .gitignore y carpetas ruidosas.
    #[arg(long)]
    pub all: bool,

    /// No aplicar las reglas .gitignore / .ignore (se siguen omitiendo ocultos y carpetas ruidosas).
    #[arg(long)]
    pub no_ignore: bool,

    /// No usar el índice: recorrer el disco en vivo sin leer ni actualizar la base de datos.
    #[arg(long)]
    pub no_index: bool,

    /// Reconstruir el índice del directorio desde cero antes de buscar.
    #[arg(long)]
    pub reindex: bool,

    /// Solo archivos con estas extensiones, separadas por comas (ej. `rs,toml` o `.jpg,.png`).
    #[arg(long, value_name = "LISTA")]
    pub ext: Option<String>,

    /// Tamaño mínimo (ej. `100`, `4k`, `1.5MB`, `2GiB`).
    #[arg(long, value_name = "TAMAÑO")]
    pub min_size: Option<String>,

    /// Tamaño máximo (ej. `1KB`, `10mb`).
    #[arg(long, value_name = "TAMAÑO")]
    pub max_size: Option<String>,

    /// Filtro por fecha de modificación: `7d`, `24h`, `30m`, `2w`, `2025-01-01`,
    /// `>2025-01-01` (después de) o `<2025-01-01` (antes de).
    #[arg(long, value_name = "FECHA")]
    pub modified: Option<String>,

    /// Modo interactivo (TUI): filtrar en vivo, navegar, revelar, renombrar y enviar a la papelera.
    #[arg(short, long)]
    pub interactive: bool,

    /// Número máximo de resultados que se muestran.
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,

    /// Salida en formato JSON (un objeto con la consulta, la raíz y los resultados).
    #[arg(long)]
    pub json: bool,

    /// Mostrar solo las rutas absolutas, una por línea.
    #[arg(long)]
    pub paths_only: bool,

    /// Desactiva los colores y el resaltado.
    #[arg(long)]
    pub no_color: bool,

    /// No emitir hipervínculos (se desactivan solos cuando la salida no es un terminal).
    #[arg(long)]
    pub no_links: bool,

    /// Qué tipo de hipervínculo emitir: el protocolo `bfind://` si está registrado
    /// (con respaldo `file:///`), o siempre uno de los dos.
    #[arg(
        long,
        value_enum,
        value_name = "MODO",
        default_value_t = LinkMode::Auto,
        conflicts_with = "no_links"
    )]
    pub links: LinkMode,

    /// Muestra un resumen de la ayuda.
    #[arg(short = 'h', action = clap::ArgAction::HelpShort, global = true)]
    help_short: Option<bool>,

    /// Muestra la ayuda completa, con ejemplos.
    #[arg(long = "help", action = clap::ArgAction::HelpLong, global = true)]
    help_long: Option<bool>,

    /// Muestra la versión.
    #[arg(short = 'V', long = "version", action = clap::ArgAction::Version)]
    version: Option<bool>,
}

/// Subcomandos de `bfind`.
#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Gestiona el índice persistente: indexar un directorio, ver su estado o limpiarlo.
    Index {
        /// Directorio que indexar ahora mismo (por defecto: el actual).
        #[arg(conflicts_with_all = ["status", "prune"])]
        path: Option<PathBuf>,

        /// Muestra las raíces indexadas con su número de entradas y última actualización.
        #[arg(long)]
        status: bool,

        /// Elimina del índice las raíces cuyo directorio ya no existe y compacta la base de datos.
        #[arg(long, conflicts_with = "status")]
        prune: bool,
    },

    /// Detecta archivos duplicados por contenido (tamaño → hash parcial → hash BLAKE3 completo;
    /// los EPUB/CBZ/ZIP también por su contenido interno).
    #[command(
        after_help = "\nEJEMPLOS:\n  bfind dup                                     Duplicados del directorio actual\n  bfind dup ~/Descargas --min-size 10MB         Solo archivos de 10 MB o más\n  bfind dup --min-size 0                        Incluye también archivos vacíos (0 B)\n  bfind dup --exact                             EPUB/ZIP solo si son idénticos byte a byte\n  bfind dup --export json --out dups.json       Exporta el informe a JSON\n  bfind dup --export csv --out dups.csv         Exporta el informe a CSV\n  bfind dup -i                                  Selecciona duplicados y los envía a la papelera"
    )]
    Dup {
        /// Directorio que analizar (por defecto: el actual).
        path: Option<PathBuf>,

        /// Ignora archivos menores que este tamaño (por defecto se omiten los archivos vacíos).
        #[arg(long, value_name = "TAMAÑO")]
        min_size: Option<String>,

        /// Modo interactivo para seleccionar duplicados y enviarlos a la papelera.
        #[arg(short, long)]
        interactive: bool,

        /// Comparar solo byte a byte, también los EPUB, CBZ y ZIP.
        ///
        /// Por defecto, los contenedores ZIP se agrupan además si tienen el mismo
        /// contenido interno (nombre, CRC-32 y tamaño de cada entrada), aunque
        /// difieran en fechas, compresión o marcadores de lectura de Calibre.
        #[arg(long)]
        exact: bool,

        /// Salida en formato JSON en la salida estándar.
        #[arg(long)]
        json: bool,

        /// Exporta los grupos de duplicados a JSON o CSV.
        #[arg(long, value_name = "FORMATO")]
        export: Option<ExportFormat>,

        /// Archivo de destino de `--export` (por defecto: la salida estándar).
        #[arg(long, value_name = "ARCHIVO", requires = "export")]
        out: Option<PathBuf>,

        /// No ignorar nada: incluye ocultos, archivos excluidos por .gitignore y carpetas ruidosas.
        #[arg(long)]
        all: bool,

        /// No aplicar las reglas .gitignore / .ignore.
        #[arg(long)]
        no_ignore: bool,

        /// Desactiva los colores.
        #[arg(long)]
        no_color: bool,

        /// No emitir hipervínculos.
        #[arg(long)]
        no_links: bool,

        /// Muestra solo las rutas de los archivos duplicados, una por línea.
        #[arg(long)]
        paths_only: bool,
    },

    /// Registra el protocolo `bfind://` para el usuario actual.
    InstallProtocol {
        /// Ejecutable que asociar (por defecto: el `bfind` que se está ejecutando).
        #[arg(long)]
        exe: Option<PathBuf>,
    },

    /// Elimina el registro del protocolo `bfind://`.
    UninstallProtocol,

    /// Abre el explorador de archivos con la ruta indicada en una URL `bfind://reveal?path=...`.
    ///
    /// Lo invoca el sistema al pulsar un hipervínculo; también puede llamarse a mano.
    Reveal {
        /// URL del protocolo, ej. `bfind://reveal?path=%2Ftmp%2Farchivo.txt`.
        #[arg(value_name = "URL")]
        url: String,
    },
}

/// Formatos de exportación de `bfind dup --export`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ExportFormat {
    /// Lista de grupos con sus archivos (compatible con `--json`).
    Json,
    /// Una fila por archivo: grupo, hash, tamaño y ruta.
    Csv,
}

/// Si el proceso se lanzó desde el protocolo (p. ej. el paquete `bfind.app` de macOS
/// recibe la URL como único argumento), devuelve esa URL.
pub fn protocol_launch() -> Option<String> {
    let mut args = std::env::args_os();
    let _program = args.next()?;
    let first = args.next()?;
    let second = args.next();
    if second.is_some() {
        return None;
    }
    let first = first.to_str()?.to_string();
    first
        .get(..SCHEME_LEN)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bfind://"))
        .then_some(first)
}

const SCHEME_LEN: usize = "bfind://".len();

impl Cli {
    /// Resuelve la ambigüedad entre consulta y directorio: `bfind src` (con `src`
    /// existente y sin más argumentos) se interpreta como «listar `src`», igual que
    /// `bfind '' src`. Para buscar archivos llamados `src` use `bfind src .`.
    pub fn resolve_location(&self) -> (Option<String>, Option<PathBuf>) {
        match (&self.query, &self.path) {
            (Some(query), None) if query.is_empty() => (None, None),
            (Some(query), None) if PathBuf::from(query).is_dir() => {
                (None, Some(PathBuf::from(query)))
            }
            (query, path) => (query.clone(), path.clone()),
        }
    }

    /// Opciones de recorrido compartidas derivadas de `--all` / `--no-ignore`.
    pub fn walk_options(&self) -> crate::ignore_rules::WalkOptions {
        crate::ignore_rules::WalkOptions {
            all: self.all,
            no_ignore: self.no_ignore,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn la_definicion_del_cli_es_valida() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parsea_una_busqueda_tipica() {
        let cli = Cli::try_parse_from([
            "bfind",
            "informatica",
            "src",
            "--ext",
            "rs",
            "--min-size",
            "1k",
            "--modified",
            ">2025-01-01",
        ])
        .unwrap();
        assert_eq!(cli.query.as_deref(), Some("informatica"));
        assert_eq!(cli.path.as_deref(), Some(std::path::Path::new("src")));
        assert!(!cli.case_sensitive && !cli.regex);
    }

    #[test]
    fn los_atajos_cortos_son_los_documentados() {
        // La letra corta se fija a mano: clap la deduciría de la inicial del campo
        // (`case_sensitive` → `-c`), pero la interfaz promete `-s`, `-r` e `-i`.
        let cli = Cli::try_parse_from(["bfind", "-s", "-r", "-i", "q"]).unwrap();
        assert!(cli.case_sensitive && cli.regex && cli.interactive);
        let err = Cli::try_parse_from(["bfind", "-c", "q"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[test]
    fn subcomandos() {
        let cli = Cli::try_parse_from(["bfind", "dup", "~/x", "--export", "csv"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Dup {
                export: Some(ExportFormat::Csv),
                ..
            })
        ));
        let cli = Cli::try_parse_from(["bfind", "index", "--status"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Index { status: true, .. })
        ));
        let cli = Cli::try_parse_from(["bfind", "dup", "--exact"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Dup { exact: true, .. })
        ));
    }
}
