//! Índice persistente en SQLite (una base de datos local compartida, con una fila
//! de `roots` por cada raíz indexada).
//!
//! La actualización es incremental: cada entrada guarda el número de "generación"
//! en que se vio por última vez. Al actualizar se recorre el disco y, para cada
//! archivo, solo se reescribe si cambió su tamaño, fecha o tipo; al final se
//! borran las entradas de generaciones anteriores (desaparecidas). La primera
//! búsqueda de un directorio crea la raíz automáticamente.
//!
//! Aquí también se cachean los hashes de [`crate::duplicates`] por `(size, mtime_ns)`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

use crate::ignore_rules::{WalkOptions, walk_entries};
use crate::normalize::normalize;
use crate::search::{Entry, like_pattern};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS roots (
    id           INTEGER PRIMARY KEY,
    path         TEXT NOT NULL UNIQUE,
    created_at   TEXT NOT NULL,
    last_indexed TEXT,
    gen          INTEGER NOT NULL DEFAULT 0,
    entry_count  INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS entries (
    root_id   INTEGER NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
    path      TEXT NOT NULL,
    rel       TEXT NOT NULL,
    name      TEXT NOT NULL,
    name_norm TEXT NOT NULL,
    is_dir    INTEGER NOT NULL,
    size      INTEGER NOT NULL,
    mtime_ns  INTEGER NOT NULL,
    gen       INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (root_id, path)
);

CREATE TABLE IF NOT EXISTS hashes (
    path       TEXT NOT NULL,
    size       INTEGER NOT NULL,
    mtime_ns   INTEGER NOT NULL,
    partial    BLOB NOT NULL,
    full       BLOB NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (path, size, mtime_ns)
);
"#;

/// Manejador de la base de datos del índice.
pub struct Index {
    conn: Connection,
}

/// Una raíz indexada, tal y como se lista en `bfind index --status`.
#[derive(Debug, Clone)]
pub struct RootInfo {
    pub id: i64,
    pub path: PathBuf,
    pub entries: i64,
    pub last_indexed: Option<String>,
}

/// Resumen de una pasada de indexación.
#[derive(Debug, Clone, Default)]
pub struct UpdateStats {
    /// Entradas vistas en el recorrido.
    pub entries: usize,
    /// Entradas insertadas o modificadas.
    pub changed: usize,
    /// Entradas borradas por haber desaparecido del disco.
    pub removed: usize,
    /// Errores de acceso (permisos, archivos en uso...). Se omiten sin abortar.
    pub errors: usize,
    /// `true` si se reconstruyó desde cero (primera vez o `--reindex`).
    pub full: bool,
    pub elapsed: Duration,
}

/// Directorio de datos de `bfind` (dependiente de la plataforma):
/// `%LOCALAPPDATA%\bfind` en Windows, `~/Library/Application Support/bfind` en macOS
/// y `$XDG_DATA_HOME/bfind` (o `~/.local/share/bfind`) en Linux.
/// Se puede redirigir con `BFIND_DATA_DIR` (útil para pruebas aisladas).
pub fn data_dir() -> Result<PathBuf> {
    if let Some(override_dir) = std::env::var_os("BFIND_DATA_DIR")
        && !override_dir.is_empty()
    {
        return Ok(PathBuf::from(override_dir));
    }
    let base = dirs::data_local_dir()
        .or_else(dirs::home_dir)
        .context("no se pudo determinar el directorio de datos del usuario")?;
    Ok(base.join("bfind"))
}

/// Ruta del archivo `bfind.db`.
pub fn db_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("bfind.db"))
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

impl Index {
    /// Abre (o crea) la base de datos con el modo WAL activado.
    pub fn open() -> Result<Self> {
        let dir = data_dir()?;
        std::fs::create_dir_all(&dir).with_context(|| {
            format!("no se pudo crear el directorio de datos {}", dir.display())
        })?;
        let path = db_path()?;
        let conn = Connection::open(&path)
            .with_context(|| format!("no se pudo abrir el índice {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA)?;
        Self::migrate_hashes_table(&conn)?;
        Ok(Self { conn })
    }

    /// Si existe una tabla `hashes` antigua sin columna `path` (que podía mezclar
    /// archivos distintos con el mismo `(size, mtime_ns, partial)`), la recrea.
    /// Al ser únicamente una caché, recrearla no pierde ningún dato del usuario.
    fn migrate_hashes_table(conn: &Connection) -> Result<()> {
        let mut stmt = conn.prepare("PRAGMA table_info(hashes)")?;
        let has_path = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .any(|col| col.is_ok_and(|name| name == "path"));
        drop(stmt);
        if !has_path {
            conn.execute_batch(
                "DROP TABLE IF EXISTS hashes;
                 CREATE TABLE hashes (
                     path       TEXT NOT NULL,
                     size       INTEGER NOT NULL,
                     mtime_ns   INTEGER NOT NULL,
                     partial    BLOB NOT NULL,
                     full       BLOB NOT NULL,
                     created_at TEXT NOT NULL,
                     PRIMARY KEY (path, size, mtime_ns)
                 );",
            )?;
        }
        Ok(())
    }

    /// Actualiza (o crea) el índice de `root` de forma incremental. Con `force`
    /// se descarta primero el contenido anterior y se reconstruye por completo.
    pub fn update_root(&self, root: &Path, opts: WalkOptions, force: bool) -> Result<UpdateStats> {
        let start = Instant::now();
        let root_text = text(root);
        let now = chrono::Local::now().to_rfc3339();
        let tx = self.conn.unchecked_transaction()?;

        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM roots WHERE path = ?1",
                params![root_text],
                |r| r.get(0),
            )
            .optional()?;

        let (root_id, full) = match existing {
            Some(id) if !force => (id, false),
            Some(id) => {
                tx.execute("DELETE FROM entries WHERE root_id = ?1", params![id])?;
                (id, true)
            }
            None => {
                tx.execute(
                    "INSERT INTO roots (path, created_at, gen) VALUES (?1, ?2, 0)",
                    params![root_text, now],
                )?;
                (tx.last_insert_rowid(), true)
            }
        };

        let generation: i64 = tx.query_row(
            "SELECT gen FROM roots WHERE id = ?1",
            params![root_id],
            |r| r.get::<_, i64>(0),
        )? + 1;
        tx.execute(
            "UPDATE roots SET gen = ?1, last_indexed = ?2 WHERE id = ?3",
            params![generation, now, root_id],
        )?;

        let mut stats = UpdateStats {
            full,
            ..UpdateStats::default()
        };
        {
            // 1) Si el archivo no cambió, solo se marca como visto en esta generación.
            let mut touch = tx.prepare_cached(
                "UPDATE entries SET gen = ?1
                 WHERE root_id = ?2 AND path = ?3 AND size = ?4 AND mtime_ns = ?5 AND is_dir = ?6 AND name = ?7",
            )?;
            // 2) Si es nuevo o cambió, se inserta o actualiza.
            let mut upsert = tx.prepare_cached(
                "INSERT INTO entries (root_id, path, rel, name, name_norm, is_dir, size, mtime_ns, gen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT (root_id, path) DO UPDATE SET
                     rel = excluded.rel,
                     name = excluded.name,
                     name_norm = excluded.name_norm,
                     is_dir = excluded.is_dir,
                     size = excluded.size,
                     mtime_ns = excluded.mtime_ns,
                     gen = excluded.gen",
            )?;

            for item in walk_entries(root, opts) {
                match item {
                    Ok(entry) => {
                        let path = text(&entry.path());
                        let untouched = touch.execute(params![
                            generation,
                            root_id,
                            path,
                            entry.size as i64,
                            entry.mtime_ns,
                            entry.is_dir,
                            entry.name
                        ])?;
                        if untouched == 0 {
                            upsert.execute(params![
                                root_id,
                                path,
                                entry.display(),
                                entry.name,
                                normalize(&entry.name),
                                entry.is_dir,
                                entry.size as i64,
                                entry.mtime_ns,
                                generation
                            ])?;
                            stats.changed += 1;
                        }
                        stats.entries += 1;
                    }
                    Err(_) => stats.errors += 1,
                }
            }
        }

        stats.removed = tx.execute(
            "DELETE FROM entries WHERE root_id = ?1 AND gen <> ?2",
            params![root_id, generation],
        )?;
        tx.execute(
            "UPDATE roots SET entry_count = (SELECT COUNT(*) FROM entries WHERE root_id = ?1) WHERE id = ?1",
            params![root_id],
        )?;
        tx.commit()?;
        stats.elapsed = start.elapsed();
        Ok(stats)
    }

    /// Entradas indexadas de `root`. Con `needle` (aguja ya normalizada) se
    /// prefiltran en SQL las que la contienen; el criterio definitivo lo aplica
    /// siempre [`crate::search::Matcher`] en memoria.
    pub fn entries_for(&self, root: &Path, needle: Option<&str>) -> Result<Vec<Entry>> {
        let root = root.to_path_buf();
        let mut entries = Vec::new();
        match needle {
            Some(needle) => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT rel, name, is_dir, size, mtime_ns FROM entries
                     WHERE root_id = (SELECT id FROM roots WHERE path = ?1)
                       AND name_norm LIKE ?2 ESCAPE '\\'",
                )?;
                let rows = stmt.query_map(params![text(&root), like_pattern(needle)], |row| {
                    Ok(EntryRow {
                        rel: row.get(0)?,
                        name: row.get(1)?,
                        is_dir: row.get(2)?,
                        size: row.get::<_, i64>(3)?.max(0) as u64,
                        mtime_ns: row.get(4)?,
                    })
                })?;
                for row in rows {
                    entries.push(row?.into_entry(&root));
                }
            }
            None => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT rel, name, is_dir, size, mtime_ns FROM entries
                     WHERE root_id = (SELECT id FROM roots WHERE path = ?1)",
                )?;
                let rows = stmt.query_map(params![text(&root)], |row| {
                    Ok(EntryRow {
                        rel: row.get(0)?,
                        name: row.get(1)?,
                        is_dir: row.get(2)?,
                        size: row.get::<_, i64>(3)?.max(0) as u64,
                        mtime_ns: row.get(4)?,
                    })
                })?;
                for row in rows {
                    entries.push(row?.into_entry(&root));
                }
            }
        }
        Ok(entries)
    }

    /// Todas las raíces indexadas.
    pub fn roots(&self) -> Result<Vec<RootInfo>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, path, entry_count, last_indexed FROM roots ORDER BY path",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(RootInfo {
                id: row.get(0)?,
                path: PathBuf::from(row.get::<_, String>(1)?),
                entries: row.get(2)?,
                last_indexed: row.get(3)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("no se pudo leer la lista de raíces indexadas")
    }

    /// Elimina las raíces cuyo directorio ya no existe y compacta la base de datos.
    /// Devuelve cuántas raíces se eliminaron.
    pub fn prune(&self) -> Result<usize> {
        let mut removed = 0;
        for root in self.roots()? {
            if !root.path.exists() {
                self.conn
                    .execute("DELETE FROM roots WHERE id = ?1", params![root.id])?;
                removed += 1;
            }
        }
        if removed > 0 {
            self.conn.execute_batch("VACUUM")?;
        }
        Ok(removed)
    }

    /// Hashes cacheados para `(path, size, mtime_ns)`: `(hash_parcial, hash_completo)`.
    pub fn cached_hash(
        &self,
        path: &Path,
        size: u64,
        mtime_ns: i64,
    ) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        let row = self
            .conn
            .query_row(
                "SELECT partial, full FROM hashes WHERE path = ?1 AND size = ?2 AND mtime_ns = ?3",
                params![text(path), size as i64, mtime_ns],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(row)
    }

    /// Guarda (o reemplaza) los hashes de `(path, size, mtime_ns)`.
    pub fn store_hash(
        &self,
        path: &Path,
        size: u64,
        mtime_ns: i64,
        partial: &[u8],
        full: &[u8],
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO hashes (path, size, mtime_ns, partial, full, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (path, size, mtime_ns) DO UPDATE SET
                 partial = excluded.partial,
                 full = excluded.full,
                 created_at = excluded.created_at",
            params![
                text(path),
                size as i64,
                mtime_ns,
                partial,
                full,
                chrono::Local::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }
}

/// Fila leída de la tabla `entries`.
struct EntryRow {
    rel: String,
    name: String,
    is_dir: bool,
    size: u64,
    mtime_ns: i64,
}

impl EntryRow {
    fn into_entry(self, root: &Path) -> Entry {
        Entry {
            root: root.to_path_buf(),
            rel: PathBuf::from(self.rel),
            name: self.name,
            is_dir: self.is_dir,
            size: self.size,
            mtime_ns: self.mtime_ns,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crea_el_esquema_en_memoria() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute_batch(SCHEMA).unwrap(); // idempotente
        Index::migrate_hashes_table(&conn).unwrap();
    }

    #[test]
    fn migra_tabla_hashes_antigua_sin_columna_path() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE hashes (
                size INTEGER NOT NULL,
                mtime_ns INTEGER NOT NULL,
                partial BLOB NOT NULL,
                full BLOB NOT NULL,
                created_at TEXT NOT NULL,
                PRIMARY KEY (size, mtime_ns)
            );",
        )
        .unwrap();
        Index::migrate_hashes_table(&conn).unwrap();
        let mut stmt = conn.prepare("PRAGMA table_info(hashes)").unwrap();
        let has_path = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .any(|col| col.unwrap() == "path");
        assert!(has_path);
    }
}
