# bfind

Buscador de archivos para la línea de órdenes, multiplataforma (Windows, Linux y macOS), escrito en Rust.

`bfind` encuentra archivos y carpetas **sin importar mayúsculas ni tildes** (`bfind informatica` encuentra `Informática.md`), mantiene un **índice persistente en SQLite** para que las búsquedas sean instantáneas, muestra cada resultado con su **tamaño legible** y un **hipervínculo que lo revela en el explorador de archivos**, y detecta **archivos duplicados por contenido**.

```text
$ bfind informatica
docs\informatica.md  [1,5 KB] ─────────────────────  ↗ revelar
src\Informática\     ──────────────────────────────  ↗ revelar
```

## Índice

- [Instalación](#instalación)
- [Inicio rápido](#inicio-rápido)
- [Búsqueda](#búsqueda)
  - [Índice persistente](#índice-persistente)
  - [Qué se ignora por defecto](#qué-se-ignora-por-defecto)
  - [Filtros](#filtros)
  - [Salida: colores, hipervínculos, JSON](#salida-colores-hipervínculos-json)
  - [Modo interactivo](#modo-interactivo)
- [Protocolo `bfind://` (hipervínculos)](#protocolo-bfind-hipervínculos)
- [Duplicados](#duplicados)
- [Referencia de opciones](#referencia-de-opciones)
- [Dónde se guardan los datos](#dónde-se-guardan-los-datos)
- [Desarrollo](#desarrollo)

## Instalación

Requiere Rust 1.88 o posterior (probado con 1.100.1).

```sh
git clone <este-repositorio> && cd bfind
cargo build --release
```

El ejecutable queda en `target/release/bfind` (o `target\release\bfind.exe` en Windows). Añada ese directorio a su `PATH`, o copie el ejecutable a uno que ya lo esté:

| Plataforma | Ubicación habitual                                |
| ---------- | ------------------------------------------------- |
| Windows    | `%USERPROFILE%\.cargo\bin\bfind.exe`              |
| Linux      | `~/.local/bin/bfind`                              |
| macOS      | `/usr/local/bin/bfind` o `~/.local/bin/bfind`     |

> Importante: registre el protocolo **después** de colocar el ejecutable en su ubicación definitiva (ver [Protocolo](#protocolo-bfind-hipervínculos)), porque el registro guarda la ruta del binario. Si lo mueve, vuelva a ejecutar `bfind install-protocol`.

La compilación no necesita dependencias externas: SQLite se compila junto con `bfind` (característica `bundled` de `rusqlite`).

## Inicio rápido

```sh
bfind                        # lista todo el directorio actual
bfind informatica            # sin importar tildes ni mayúsculas
bfind -s Main                # sensible a mayúsculas
bfind -r '^IMG_\d{4}\.jpg$'  # expresión regular
bfind "" src --ext rs,toml   # todos los .rs y .toml de src
bfind video --min-size 100MB --modified 7d
bfind -i                     # modo interactivo
bfind dup                    # archivos duplicados
bfind install-protocol       # activa los hipervínculos «revelar»
```

Si no se indica directorio, se busca en el directorio actual (`.`).

**Consulta o directorio.** La forma general es `bfind [CONSULTA] [RUTA]`. Si el primer argumento es una carpeta existente y no hay segundo argumento, se interpreta como la ruta: `bfind src` lista `src`. Para buscar archivos que se llamen `src`, escriba `bfind src .`.

## Búsqueda

| Opción | Descripción |
| ------ | ----------- |
| `-s`, `--case-sensitive` | Distingue mayúsculas de minúsculas (la búsqueda es literal, también con tildes). |
| `-r`, `--regex` | La consulta es una expresión regular (sintaxis de Rust `regex`; no admite *lookaround*). |
| `--ext LISTA` | Solo archivos con estas extensiones, separadas por comas: `rs,toml` o `.jpg,.png`. |
| `--min-size`, `--max-size` | Límites de tamaño: `500`, `4k`, `1.5MB`, `2GiB`. |
| `--modified FECHA` | Fecha de modificación: `7d`, `24h`, `30m`, `2w`, `2025-01-01`, `>2025-01-01` (después de), `<2025-01-01` (antes de). |
| `--limit N` | Muestra como máximo `N` resultados. |

La coincidencia se aplica sobre el **nombre** del archivo o carpeta, no sobre la ruta completa. La consulta vacía (`bfind ''`) coincide con todo y resulta útil combinada con filtros.

**Tamaños.** Un sufijo suelto (`k`, `m`, `g`, `t`) y las formas `KiB/MiB/GiB` son potencias de 1024; `KB/MB/GB` son potencias de 1000. Sin sufijo, bytes.

### Índice persistente

La primera vez que se busca en un directorio, `bfind` lo indexa en una base de datos SQLite local (modo WAL). En las búsquedas siguientes actualiza el índice **de forma incremental**: recorre el disco, reescribe solo las entradas que cambiaron de tamaño, fecha o tipo, y elimina las que ya no existen. Todo ocurre de forma transparente; no hace falta ejecutar ninguna orden.

| Opción | Descripción |
| ------ | ----------- |
| `--no-index` | No usa ni toca el índice: recorre el disco en el momento. |
| `--reindex` | Descarta el índice del directorio y lo reconstruye desde cero antes de buscar. |

Gestión explícita con el subcomando `index`:

```sh
bfind index            # indexa (o actualiza) el directorio actual ahora mismo
bfind index ~/Proyecto # indexa ese directorio
bfind index --status   # raíces indexadas, nº de entradas y última actualización
bfind index --prune    # elimina las raíces cuyo directorio ya no existe
```

`--all` y `--no-ignore` fuerzan una búsqueda en vivo (sin índice), porque el índice nunca contiene los archivos que esas opciones incorporan.

### Qué se ignora por defecto

Para mantener los resultados útiles y el índice pequeño, por defecto se omiten:

- los archivos y carpetas **ocultos** (que empiezan por `.`);
- los archivos excluidos por reglas **`.gitignore`**, `.git/info/exclude`, `.ignore` y las reglas globales de git, también en los directorios padre y fuera de un repositorio;
- las **carpetas ruidosas**: `node_modules`, `target`, `.git`, `dist`, `build`, `__pycache__`, `.venv`, `.idea`, `.next`, `Pods`, `DerivedData` y otras (la lista completa está en `src/ignore_rules.rs`).

| Opción | Descripción |
| ------ | ----------- |
| `--no-ignore` | No aplica las reglas `.gitignore` / `.ignore`. Se siguen omitiendo ocultos y carpetas ruidosas. |
| `--all` | No ignora nada: incluye ocultos, archivos ignorados y carpetas ruidosas. |

Los enlaces simbólicos no se siguen, para evitar bucles y resultados duplicados.

### Salida: colores, hipervínculos, JSON

Por defecto los resultados se muestran como una lista limpia, con las coincidencias **resaltadas en color**, el **tamaño legible de cada archivo** entre corchetes justo detrás de la ruta (por ejemplo `[1,5 KB]`, con unidades de 1024 aunque se escriban `KB/MB/GB/TB`; las carpetas no lo muestran) y, a la derecha de cada línea, un **hipervínculo**. En terminales estrechos la ruta se acorta con `…` para que el tamaño y el hipervínculo sigan alineados a la derecha:

| Opción | Descripción |
| ------ | ----------- |
| `--no-color` | Desactiva colores y resaltado. |
| `--no-links` | No emite hipervínculos. |
| `--links MODO` | `auto` (por defecto), `protocol`, `file` u `off`. |
| `--paths-only` | Solo las rutas absolutas, una por línea. |
| `--json` | Un objeto JSON con la consulta, la raíz y los resultados. |

Los colores y los enlaces se desactivan automáticamente cuando la salida **no es un terminal** (por ejemplo, al redirigir a un archivo o a `| grep`), así que las tuberías reciben siempre texto limpio. Los colores también se desactivan si existe la variable de entorno `NO_COLOR`.

```sh
bfind fotos --paths-only | xargs -d '\n' ls -lh     # Linux/macOS
bfind "" --ext rs --json > resultados.json
```

Ejemplo de salida JSON:

```json
{
  "query": "",
  "root": "/home/ana/proyecto",
  "count": 1,
  "results": [
    {
      "path": "/home/ana/proyecto/src/main.rs",
      "rel": "src/main.rs",
      "name": "main.rs",
      "is_dir": false,
      "size": 132,
      "mtime": "2025-01-01T12:00:00.123456789+01:00",
      "link": "bfind://reveal?path=%2Fhome%2Fana%2Fproyecto%2Fsrc%2Fmain.rs"
    }
  ]
}
```

### Modo interactivo

```sh
bfind -i [RUTA]
bfind -i -r
```

Abre una interfaz de terminal (ratatui) en la que los resultados se filtran **mientras se escribe**.

| Tecla | Acción |
| ----- | ------ |
| ↑ ↓ RePág AvPág | Navegar por los resultados. |
| `Enter` | Revelar el elemento en el explorador de archivos. |
| `Ctrl+R` | Renombrar el elemento seleccionado. |
| `Ctrl+D` o `Supr` | Enviar el elemento a la **papelera** (pide confirmación). |
| `Ctrl+U` | Vaciar la consulta. |
| `Esc` o `Ctrl+C` | Salir. |

Al salir se listan las acciones realizadas. Los archivos enviados a la papelera se pueden restaurar desde el explorador de archivos del sistema; `bfind` nunca borra de forma permanente.

Las acciones usan combinaciones con `Ctrl` porque las teclas normales se emplean para escribir la consulta.

## Protocolo `bfind://` (hipervínculos)

El hipervínculo de cada resultado usa el protocolo `bfind://reveal?path=<ruta codificada>`. Al pulsarlo, el sistema invoca `bfind reveal <url>`, que abre el explorador de archivos **con el archivo seleccionado dentro de su carpeta**. Si el protocolo no está registrado, el enlace usa en su lugar `file:///carpeta_padre/`, que abre la carpeta contenedora.

| Comando | Descripción |
| ------- | ----------- |
| `bfind install-protocol` | Registra el protocolo para el usuario actual (con `--exe RUTA` se asocia un ejecutable distinto del que se está ejecutando). |
| `bfind uninstall-protocol` | Elimina el registro. |
| `bfind reveal URL` | Revela la ruta indicada (lo invoca el sistema; también puede llamarse a mano). |

Qué hace `install-protocol` en cada plataforma. Siempre para el usuario actual; no necesita permisos de administrador.

| Plataforma | Registro | Revelado |
| ---------- | -------- | -------- |
| Windows | Clave de registro `HKCU\Software\Classes\bfind` con `shell\open\command` = `"<bfind.exe>" reveal "%1"`. | `SHOpenFolderAndSelectItems` (o `explorer.exe <raíz>` para raíces de unidad) |
| macOS | Paquete `~/Applications/bfind.app` cuyo `Info.plist` declara el esquema `bfind`. | `open -R <ruta>` |
| Linux | `~/.local/share/applications/bfind-protocol.desktop`, asociado con `xdg-mime`. | D-Bus `org.freedesktop.FileManager1.ShowItems`; si no está disponible, `xdg-open <carpeta_padre>`. |

Para probarlo:

```sh
bfind install-protocol
bfind reveal 'bfind://reveal?path=%2Ftmp%2Farchivo.txt'
```

En macOS, tras instalar conviene cerrar y volver a abrir el terminal para que detecte los enlaces.

### Seguridad del protocolo

Cualquier programa o página web puede pedir al sistema que abra una dirección `bfind://`, por lo que el procesado es deliberadamente estricto:

1. Solo se acepta la acción `reveal` y el parámetro `path`; la ruta debe ser **absoluta** y no puede contener `..` ni caracteres nulos.
2. La ruta se **canonicaliza**, lo que exige que exista y resuelve los enlaces simbólicos antes de usarse.
3. El explorador se inicia siempre como un **proceso con argumentos separados**. `bfind` no invoca ningún shell ni interpola texto en una orden de shell, en ninguna plataforma.

El protocolo solo abre el explorador con el archivo resaltado; no ejecuta, modifica ni borra nada.

## Duplicados

```sh
bfind dup [RUTA]
```

Encuentra archivos con **contenido idéntico**, aunque tengan nombres, fechas o ubicaciones distintos, y los agrupa mostrando el **espacio recuperable** de cada grupo (lo que se liberaría conservando un solo ejemplar):

```text
Grupo 1 · 3 archivos · 512,0 MiB cada uno · recuperable 1,0 GiB
  blake3:9a1b…
  Descargas/vacaciones_001.mp4
  Descargas/vacaciones (copia).mp4
  Copias/VIDEO_0001.mp4

2 grupos · 5 archivos duplicados · 1,2 GiB recuperables
1432 archivos analizados · 64 hashes calculados · 12 de la caché · 820ms
```

Para leer lo menos posible se aplica un pipeline de tres fases:

1. **Tamaño exacto.** Dos archivos con tamaño distinto no pueden ser iguales; solo siguen los grupos con el mismo tamaño.
2. **Hash parcial.** BLAKE3 de los primeros y los últimos 64 KiB (o del archivo completo si mide 128 KiB o menos).
3. **Hash completo.** BLAKE3 de todo el archivo, calculado en paralelo usando todos los núcleos. Los hashes se guardan en la base de datos por `(tamaño, fecha de modificación)`, de modo que ejecuciones posteriores no vuelven a leer los archivos que no cambiaron.

### EPUB, CBZ y ZIP: comparación por contenido interno

Algunos lectores modifican el propio archivo al abrirlo: el visor de Calibre, por ejemplo, guarda la última posición de lectura dentro del EPUB (`META-INF/calibre_bookmarks.txt`). Dos copias del mismo libro dejan entonces de ser idénticas byte a byte.

Por eso, **por defecto**, los archivos `.epub`, `.cbz` y `.zip` se comparan además por su contenido interno. Solo se lee el directorio central del ZIP (al final del archivo; no se descomprime nada) y se calcula una huella de la lista ordenada de entradas `(nombre, CRC-32, tamaño sin comprimir)`. Se ignoran:

- las fechas internas, el método y nivel de compresión, el orden de las entradas y el comentario del ZIP;
- las carpetas vacías;
- las entradas volátiles que los lectores reescriben solos (`META-INF/calibre_bookmarks.txt`).

Estos grupos se marcan como **equivalentes** (hash `zip-crc:`) para distinguirlos de las copias idénticas (`blake3:`), y pueden tener tamaños ligeramente distintos:

```text
Grupo 1 · 2 archivos equivalentes (mismo contenido ZIP/EPUB) · 12,0 MiB cada uno · recuperable 12,0 MiB
  zip-crc:5f0c… · mismo contenido interno; difieren solo metadatos (fechas, compresión, marcadores de lectura)
    Secure AI Agents.epub
    Secure AI Agents in Python.epub
```

Si un archivo no es un ZIP válido, se compara solo byte a byte. Con `--exact` se desactiva esta comparación y los EPUB/ZIP solo se agrupan si son idénticos byte a byte.

Respeta las mismas reglas de ignorado que la búsqueda (`--all` y `--no-ignore` funcionan igual).

| Opción | Descripción |
| ------ | ----------- |
| `--min-size TAMAÑO` | Ignora archivos menores. Por defecto se omiten los archivos vacíos. |
| `--exact` | EPUB/CBZ/ZIP solo si son idénticos byte a byte (sin comparar el contenido interno). |
| `--export json\|csv` | Exporta los grupos a JSON o CSV (con el campo/columna `tipo`: `identico` o `equivalente`). |
| `--out ARCHIVO` | Archivo de destino de `--export` (por defecto, la salida estándar). |
| `--json` | Salida JSON por la salida estándar. |
| `--paths-only` | Solo las rutas de los archivos duplicados. |
| `--no-color`, `--no-links` | Sin colores ni hipervínculos en el informe. |
| `-i`, `--interactive` | Seleccionar duplicados y enviarlos a la papelera. |

```sh
bfind dup ~/Descargas --min-size 10MB
bfind dup ~/Descargas --export json --out duplicados.json
bfind dup ~/Descargas --export csv --out duplicados.csv
```

### Selección interactiva de duplicados

```sh
bfind dup ~/Descargas -i
```

| Tecla | Acción |
| ----- | ------ |
| ↑ ↓ RePág AvPág | Navegar. |
| `Espacio` | Marcar o desmarcar el archivo actual. |
| `g` | Marcar (o desmarcar) el resto del grupo actual, conservando el primero. |
| `a` | Marcar (o desmarcar) los sobrantes de todos los grupos. |
| `t` | Enviar los archivos marcados a la papelera (pide confirmación con `y`). |
| `q` o `Esc` | Salir. |

Como medida de seguridad, **nunca se envía a la papelera un grupo completo**: si todos los archivos de un grupo están marcados, ese grupo se omite y se muestra un aviso. Los archivos van a la papelera del sistema operativo (`trash`), nunca se borran de forma silenciosa ni permanente.

## Referencia de opciones

```text
bfind [OPCIONES] [CONSULTA] [RUTA]

  -s, --case-sensitive       Distingue mayúsculas de minúsculas
  -r, --regex                La consulta es una expresión regular
      --ext <LISTA>          Solo estas extensiones, separadas por comas
      --min-size <TAMAÑO>    Tamaño mínimo
      --max-size <TAMAÑO>    Tamaño máximo
      --modified <FECHA>     Fecha de modificación (7d, 24h, >2025-01-01, <2025-01-01)
  -i, --interactive          Modo interactivo
      --limit <N>            Número máximo de resultados
      --all                  No ignorar nada
      --no-ignore            No aplicar las reglas .gitignore
      --no-index             No usar el índice (recorrido en vivo)
      --reindex              Reconstruir el índice antes de buscar
      --json                 Salida JSON
      --paths-only           Solo rutas absolutas
      --no-color             Sin colores
      --no-links             Sin hipervínculos
      --links <MODO>         auto | protocol | file | off
  -h, --help                 Ayuda
  -V, --version              Versión

Subcomandos:
  index                 Gestiona el índice ([RUTA] | --status | --prune)
  dup                   Duplicados por contenido
  install-protocol      Registra el protocolo bfind://
  uninstall-protocol    Elimina el registro del protocolo
  reveal <URL>          Revela la ruta de una URL bfind://
```

Ejecute `bfind --help` para ver la lista con todos los ejemplos.

## Dónde se guardan los datos

| Plataforma | Base de datos (`bfind.db`) |
| ---------- | -------------------------- |
| Windows | `%LOCALAPPDATA%\bfind\bfind.db` |
| macOS | `~/Library/Application Support/bfind/bfind.db` |
| Linux | `$XDG_DATA_HOME/bfind/bfind.db` (por defecto `~/.local/share/bfind/bfind.db`) |

La base de datos contiene únicamente rutas, nombres, tamaños y fechas de modificación de los directorios indexados, además de los hashes de los duplicados. No se copia contenido de ningún archivo ni se envía nada a la red. Para empezar de cero, borre ese archivo.

## Desarrollo

```sh
cargo build --release      # compilación optimizada
cargo test                 # pruebas unitarias
cargo clippy --all-targets # análisis estático
```

Estructura del código fuente:

| Archivo | Responsabilidad |
| ------- | --------------- |
| `src/main.rs` | Punto de entrada; decide entre índice y recorrido en vivo. |
| `src/cli.rs` | Definición de la interfaz con `clap` y textos de ayuda. |
| `src/normalize.rs` | Normalización sin tildes ni mayúsculas (`unicode-normalization`). |
| `src/ignore_rules.rs` | Reglas de ignorado (`.gitignore`, ocultos, carpetas ruidosas) y recorrido. |
| `src/index.rs` | Índice SQLite: esquema, actualización incremental, caché de hashes. |
| `src/search.rs` | Comparación de nombres, filtros y análisis de tamaños y fechas. |
| `src/duplicates.rs` | Pipeline de detección de duplicados y exportación. |
| `src/archive.rs` | Huella del contenido interno de EPUB/CBZ/ZIP (directorio central). |
| `src/links.rs` | Hipervínculos OSC 8 y codificación de direcciones. |
| `src/protocol.rs` | Registro del protocolo `bfind://` y revelado por plataforma. |
| `src/tui.rs` | Modos interactivos (`ratatui` + `crossterm`). |
| `src/output.rs` | Presentación de resultados: lista, resaltado, JSON. |

Principales dependencias: `clap`, `rusqlite` (SQLite incluido), `ignore`, `regex`, `unicode-normalization`, `blake3`, `rayon`, `ratatui`, `crossterm`, `trash`, `serde` y `serde_json`.
