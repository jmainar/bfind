//! Protocolo `bfind://reveal`: registro por plataforma y revelado seguro.
//!
//! Un hipervínculo `bfind://reveal?path=<ruta codificada>` hace que el sistema
//! invoque `bfind reveal <url>`. El procesado es estricto:
//!
//! 1. Se decodifica y valida la ruta (absoluta, sin `..`, sin caracteres nulos).
//! 2. Se canonicaliza con `canonicalize`, lo que exige que exista realmente.
//! 3. Se invoca al explorador de archivos con la ruta canónica, **siempre como
//!    argumento separado de un proceso** (nunca a través de un shell ni con
//!    interpolación de texto en una orden de shell).

use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

#[cfg(target_os = "linux")]
use crate::links::file_url;
use crate::links::{marker_path, percent_decode};

const SCHEME: &str = "bfind";

/// Registra el protocolo para el usuario actual (`bfind install-protocol`).
pub fn install(exe: Option<PathBuf>) -> Result<()> {
    let exe = match exe {
        Some(exe) => exe,
        None => std::env::current_exe().context("no se pudo localizar el ejecutable de bfind")?,
    };
    let exe = dunce::canonicalize(&exe)
        .with_context(|| format!("el ejecutable no existe: {}", exe.display()))?;
    if exe.to_string_lossy().chars().any(char::is_control) {
        bail!("la ruta del ejecutable contiene caracteres de control no permitidos");
    }

    platform_install(&exe)?;

    let marker = marker_path()?;
    if let Some(parent) = marker.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&marker, b"")?;

    println!("Protocolo `{SCHEME}://` registrado para el usuario actual.");
    println!("  Ejecutable: {}", exe.display());
    println!("  Uso:        {SCHEME}://reveal?path=<ruta codificada>");
    println!(
        "Ahora los enlaces «revelar» de bfind abrirán el explorador con el archivo seleccionado."
    );
    Ok(())
}

/// Elimina el registro del protocolo (`bfind uninstall-protocol`).
pub fn uninstall() -> Result<()> {
    platform_uninstall()?;
    match std::fs::remove_file(marker_path()?) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    println!("Protocolo `{SCHEME}://` eliminado. Los enlaces usarán `file:///`.");
    Ok(())
}

/// Punto de entrada de `bfind reveal <url>` y del arranque por el protocolo.
pub fn reveal_from_url(url: &str) -> Result<()> {
    let path = parse_reveal_url(url)?;
    reveal_path(&path)?;
    println!("Revelado: {}", path.display());
    Ok(())
}

/// Convierte una URL `bfind://reveal?path=...` en una ruta validada
/// (todavía sin comprobar que exista; eso lo hace [`reveal_path`]).
pub fn parse_reveal_url(url: &str) -> Result<PathBuf> {
    let (scheme, rest) = url
        .split_once("://")
        .with_context(|| format!("URL de protocolo inválida: `{url}`"))?;
    if !scheme.eq_ignore_ascii_case(SCHEME) {
        bail!("esquema de URL no soportado: `{scheme}` (se esperaba `{SCHEME}`)");
    }

    // `rest` tiene la forma `reveal?path=...` (se toleran barras y un fragmento `#`).
    let before_fragment = rest.split('#').next().unwrap_or_default();
    let (action, query) = before_fragment
        .split_once('?')
        .unwrap_or((before_fragment, ""));
    if !action.trim_matches('/').eq_ignore_ascii_case("reveal") {
        bail!("acción del protocolo desconocida: `{action}`");
    }

    let mut encoded: Option<&str> = None;
    for pair in query.split('&').filter(|s| !s.is_empty()) {
        let (key, value) = pair
            .split_once('=')
            .with_context(|| format!("parámetro de consulta malformado: `{pair}`"))?;
        if key != "path" {
            bail!("parámetro de protocolo no permitido: `{key}`");
        }
        if encoded.is_some() {
            bail!("la URL contiene el parámetro `path` duplicado");
        }
        encoded = Some(value);
    }
    let encoded = encoded.context("la URL no contiene el parámetro `path`")?;

    let decoded = percent_decode(encoded)?;
    if decoded.chars().any(char::is_control) {
        bail!("la ruta contiene caracteres de control o nulos");
    }
    let path = PathBuf::from(decoded);
    if !path.is_absolute() {
        bail!("la ruta debe ser absoluta: `{}`", path.display());
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        bail!("la ruta no puede contener `..`");
    }
    Ok(path)
}

/// Abre el explorador de archivos con `path` seleccionado dentro de su carpeta.
/// La ruta se canonicaliza, de modo que debe existir y se resuelven enlaces
/// simbólicos antes de usarse.
pub fn reveal_path(path: &Path) -> Result<()> {
    let canonical = dunce::canonicalize(path)
        .with_context(|| format!("la ruta no existe o no es accesible: {}", path.display()))?;
    let meta = std::fs::symlink_metadata(&canonical).context("no se pudo leer la ruta")?;
    if !meta.is_file() && !meta.is_dir() {
        bail!("no es un archivo ni una carpeta: {}", canonical.display());
    }
    platform_reveal(&canonical)
}

/// Busca un ejecutable en `PATH`, sin recurrir a un shell.
#[cfg(target_os = "linux")]
pub(crate) fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

// ---------------------------------------------------------------- Windows ---

#[cfg(windows)]
const WIN_KEY: &str = r"HKCU\Software\Classes\bfind";

#[cfg(windows)]
fn system_root() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
}

#[cfg(windows)]
fn reg_exe() -> PathBuf {
    let full = system_root().join("System32").join("reg.exe");
    if full.is_file() {
        full
    } else {
        PathBuf::from("reg.exe")
    }
}

/// Ejecuta `reg.exe` con argumentos separados (sin shell) y exige éxito.
#[cfg(windows)]
fn reg(args: &[&str]) -> Result<()> {
    let output = Command::new(reg_exe())
        .args(args)
        .output()
        .context("no se pudo ejecutar reg.exe")?;
    if !output.status.success() {
        bail!(
            "reg.exe falló: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(windows)]
fn platform_install(exe: &Path) -> Result<()> {
    let command = format!("\"{}\" reveal \"%1\"", exe.display());
    reg(&[
        "add",
        WIN_KEY,
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        "URL:Protocolo bfind",
        "/f",
    ])?;
    reg(&[
        "add",
        WIN_KEY,
        "/v",
        "URL Protocol",
        "/t",
        "REG_SZ",
        "/d",
        "",
        "/f",
    ])?;
    reg(&[
        "add",
        &format!(r"{WIN_KEY}\DefaultIcon"),
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        &format!("\"{}\",0", exe.display()),
        "/f",
    ])?;
    reg(&[
        "add",
        &format!(r"{WIN_KEY}\shell\open"),
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        "Revelar en el explorador",
        "/f",
    ])?;
    reg(&[
        "add",
        &format!(r"{WIN_KEY}\shell\open\command"),
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        &command,
        "/f",
    ])?;
    Ok(())
}

#[cfg(windows)]
fn platform_uninstall() -> Result<()> {
    let exists = Command::new(reg_exe())
        .args(["query", &format!(r"{WIN_KEY}\shell\open\command")])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if exists {
        reg(&["delete", WIN_KEY, "/f"])?;
    }
    Ok(())
}

/// Abre el Explorador de Windows mostrando `path`.
///
/// Para archivos y carpetas con directorio padre se usa la API nativa
/// `SHOpenFolderAndSelectItems` (con `ILCreateFromPathW`): evita pasar la ruta
/// por el analizador de línea de órdenes de `explorer.exe`, que falla al
/// seleccionar elementos con comas (`,`) u otros caracteres especiales en el
/// nombre. Para raíces de unidad (`C:\`) se abre la carpeta directamente.
#[cfg(windows)]
fn platform_reveal(path: &Path) -> Result<()> {
    if path.to_string_lossy().chars().any(char::is_control) {
        bail!("la ruta contiene caracteres no permitidos para el Explorador de Windows");
    }
    if path.parent().is_none() {
        return open_root_in_explorer(path);
    }
    select_in_explorer(path)
}

#[cfg(windows)]
fn select_in_explorer(path: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows_sys::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems};

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: solo se llama si `CoInitializeEx` devolvió `S_OK` o `S_FALSE` en este hilo.
                unsafe { CoUninitialize() };
            }
        }
    }

    struct PidlGuard(*mut ITEMIDLIST);
    impl Drop for PidlGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` proviene de `ILCreateFromPathW` y no se libera antes.
                unsafe { ILFree(self.0) };
            }
        }
    }

    let wide_path: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    // SAFETY: llamada sin estado para inicializar COM en este hilo.
    let hr_com = unsafe {
        CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    let should_uninit = hr_com == S_OK || hr_com == S_FALSE;
    if !should_uninit && hr_com != RPC_E_CHANGED_MODE {
        bail!("no se pudo inicializar COM para abrir el Explorador (HRESULT {hr_com:#010X})");
    }
    let _com = ComGuard(should_uninit);

    // SAFETY: `wide_path` es una cadena UTF-16 terminada en NUL y viva durante la llamada.
    let pidl = unsafe { ILCreateFromPathW(wide_path.as_ptr()) };
    if pidl.is_null() {
        bail!(
            "no se pudo resolver la ruta en el Shell de Windows: {}",
            path.display()
        );
    }
    let _pidl = PidlGuard(pidl);

    // Con `cidl == 0`, `pidlFolder` apunta directamente al elemento que se desea
    // revelar: el Shell abre su carpeta padre y lo deja seleccionado.
    // SAFETY: `pidl` es un ITEMIDLIST absoluto válido y vivo; `apidl` es nulo con `cidl == 0`.
    let hr = unsafe { SHOpenFolderAndSelectItems(pidl, 0, std::ptr::null(), 0) };
    if hr < 0 {
        bail!(
            "SHOpenFolderAndSelectItems falló al revelar {} (HRESULT {hr:#010X})",
            path.display()
        );
    }
    Ok(())
}

/// Abre la raíz de una unidad o recurso compartido tal cual con `explorer.exe`.
#[cfg(windows)]
fn open_root_in_explorer(path: &Path) -> Result<()> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW,
    };

    let text = path.display().to_string();
    if text.contains('"') {
        bail!("la ruta contiene caracteres no permitidos para el Explorador de Windows");
    }
    let explorer = system_root().join("explorer.exe");
    let explorer_text = explorer.display().to_string();
    let app_name: Vec<u16> = explorer_text
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let order = format!("\"{explorer_text}\" \"{}\"", text.trim_end_matches('\\'));
    let mut command_line: Vec<u16> = order.encode_utf16().chain(std::iter::once(0)).collect();

    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut process: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    // SAFETY: todos los punteros son nulos o apuntan a búferes vivos y del tipo
    // esperado por la API; `app_name` y `command_line` terminan en NUL.
    let created = unsafe {
        CreateProcessW(
            app_name.as_ptr(),
            command_line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            0,
            std::ptr::null(),
            std::ptr::null(),
            &startup,
            &mut process,
        )
    };
    if created == 0 {
        bail!(
            "no se pudo iniciar el Explorador de Windows: {}",
            std::io::Error::last_os_error()
        );
    }
    // SAFETY: los identificadores son válidos tras `CreateProcessW`.
    unsafe {
        if !process.hProcess.is_null() {
            CloseHandle(process.hProcess);
        }
        if !process.hThread.is_null() {
            CloseHandle(process.hThread);
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ macOS ---

#[cfg(target_os = "macos")]
fn app_bundle() -> Result<PathBuf> {
    Ok(dirs::home_dir()
        .context("no se pudo determinar el directorio personal")?
        .join("Applications")
        .join("bfind.app"))
}

/// `Contents/Info.plist` de un paquete mínimo que declara el esquema `bfind`.
#[cfg(target_os = "macos")]
fn info_plist() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>bfind</string>
    <key>CFBundleDisplayName</key><string>bfind</string>
    <key>CFBundleIdentifier</key><string>dev.bfind.protocol</string>
    <key>CFBundleVersion</key><string>{}</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleExecutable</key><string>bfind</string>
    <key>LSBackgroundOnly</key><true/>
    <key>CFBundleURLTypes</key>
    <array>
        <dict>
            <key>CFBundleURLName</key><string>Protocolo bfind</string>
            <key>CFBundleTypeRole</key><string>Viewer</string>
            <key>CFBundleURLSchemes</key>
            <array><string>{SCHEME}</string></array>
        </dict>
    </array>
</dict>
</plist>
"#,
        env!("CARGO_PKG_VERSION")
    )
}

/// Ruta de la herramienta de Launch Services que fuerza el registro de aplicaciones.
#[cfg(target_os = "macos")]
const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

/// En macOS un esquema de URL solo se puede declarar desde un paquete `.app`, así
/// que se crea `~/Applications/bfind.app` con una copia del ejecutable (que ya
/// sabe procesar la URL cuando se le pasa como primer argumento).
#[cfg(target_os = "macos")]
fn platform_install(exe: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let contents = app_bundle()?.join("Contents");
    let macos_dir = contents.join("MacOS");
    std::fs::create_dir_all(&macos_dir)
        .with_context(|| format!("no se pudo crear {}", macos_dir.display()))?;

    let binary = macos_dir.join("bfind");
    std::fs::copy(exe, &binary)
        .with_context(|| format!("no se pudo copiar {} en el paquete", exe.display()))?;
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))?;
    std::fs::write(contents.join("Info.plist"), info_plist())?;

    // Launch Services detecta el paquete por sí solo; se le ayuda si la herramienta existe.
    if Path::new(LSREGISTER).exists() {
        let _ = Command::new(LSREGISTER)
            .arg("-f")
            .arg(app_bundle()?)
            .stderr(std::process::Stdio::null())
            .status();
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn platform_uninstall() -> Result<()> {
    let bundle = app_bundle()?;
    if bundle.exists() {
        if Path::new(LSREGISTER).exists() {
            let _ = Command::new(LSREGISTER)
                .arg("-u")
                .arg(&bundle)
                .stderr(std::process::Stdio::null())
                .status();
        }
        std::fs::remove_dir_all(&bundle)
            .with_context(|| format!("no se pudo eliminar {}", bundle.display()))?;
    }
    Ok(())
}

/// `open -R <ruta>` revela la ruta en Finder.
#[cfg(target_os = "macos")]
fn platform_reveal(path: &Path) -> Result<()> {
    let status = Command::new("open")
        .arg("-R")
        .arg(path)
        .status()
        .context("no se pudo ejecutar `open`")?;
    if !status.success() {
        bail!("`open -R` falló con estado {status}");
    }
    Ok(())
}

// ------------------------------------------------------------------ Linux ---

#[cfg(target_os = "linux")]
const DESKTOP_FILE: &str = "bfind-protocol.desktop";

#[cfg(target_os = "linux")]
fn desktop_dir() -> Result<PathBuf> {
    Ok(dirs::data_local_dir()
        .context("no se pudo determinar el directorio de datos local")?
        .join("applications"))
}

/// Entrecomilla un argumento para la clave `Exec` de un archivo `.desktop`
/// (escapa `%` y los caracteres reservados según la especificación).
#[cfg(target_os = "linux")]
fn desktop_exec_arg(arg: &str) -> String {
    let escaped = arg.replace('%', "%%");
    let reserved = |c: char| {
        matches!(
            c,
            '"' | '\\' | '`' | '$' | '<' | '>' | '|' | ';' | '&' | '^'
        ) || c.is_whitespace()
    };
    if escaped.chars().any(reserved) {
        let inner: String = escaped
            .chars()
            .flat_map(|c| {
                if matches!(c, '"' | '\\' | '`' | '$') {
                    vec!['\\', c]
                } else {
                    vec![c]
                }
            })
            .collect();
        format!("\"{inner}\"")
    } else {
        escaped
    }
}

/// Instala `~/.local/share/applications/bfind-protocol.desktop` y lo asocia al
/// esquema con `xdg-mime` (cuando está disponible).
#[cfg(target_os = "linux")]
fn platform_install(exe: &Path) -> Result<()> {
    let dir = desktop_dir()?;
    std::fs::create_dir_all(&dir).with_context(|| format!("no se pudo crear {}", dir.display()))?;
    let content = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=bfind (revelar archivo)\n\
         Comment=Abre el explorador de archivos con el archivo seleccionado\n\
         Exec={} reveal %u\n\
         NoDisplay=true\n\
         Terminal=false\n\
         MimeType=x-scheme-handler/{SCHEME};\n\
         Categories=Utility;\n",
        desktop_exec_arg(&exe.to_string_lossy())
    );
    let file = dir.join(DESKTOP_FILE);
    std::fs::write(&file, content)
        .with_context(|| format!("no se pudo escribir {}", file.display()))?;

    if let Some(xdg_mime) = find_in_path("xdg-mime") {
        let status = Command::new(xdg_mime)
            .args([
                "default",
                DESKTOP_FILE,
                &format!("x-scheme-handler/{SCHEME}"),
            ])
            .status()
            .context("no se pudo ejecutar xdg-mime")?;
        if !status.success() {
            bail!("xdg-mime no pudo asociar el esquema `{SCHEME}://`");
        }
    }
    if let Some(update) = find_in_path("update-desktop-database") {
        let _ = Command::new(update)
            .arg(&dir)
            .stderr(std::process::Stdio::null())
            .status();
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn platform_uninstall() -> Result<()> {
    let file = desktop_dir()?.join(DESKTOP_FILE);
    match std::fs::remove_file(&file) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    if let Some(update) = find_in_path("update-desktop-database") {
        if let Some(dir) = file.parent() {
            let _ = Command::new(update)
                .arg(dir)
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
    Ok(())
}

/// Intenta primero el interfaz D-Bus `org.freedesktop.FileManager1.ShowItems`
/// (Nautilus, Dolphin, Nemo...), que resalta el archivo dentro de su carpeta.
/// Si no está disponible, abre la carpeta padre con `xdg-open`.
#[cfg(target_os = "linux")]
fn platform_reveal(path: &Path) -> Result<()> {
    if let Some(dbus_send) = find_in_path("dbus-send") {
        let uri = file_url(path, false);
        let highlighted = Command::new(dbus_send)
            .args([
                "--session",
                "--print-reply",
                "--dest=org.freedesktop.FileManager1",
                "/org/freedesktop/FileManager1",
                "org.freedesktop.FileManager1.ShowItems",
                &format!("array:string:{uri}"),
                "string:",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if highlighted {
            return Ok(());
        }
    }

    let xdg_open = find_in_path("xdg-open")
        .context("no se encontró `dbus-send` ni `xdg-open` para abrir el explorador de archivos")?;
    let parent = path.parent().unwrap_or(path);
    let status = Command::new(xdg_open)
        .arg(parent)
        .status()
        .context("no se pudo ejecutar xdg-open")?;
    if !status.success() {
        bail!(
            "xdg-open falló con estado {status} al abrir {}",
            parent.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::links::reveal_url;

    #[test]
    fn acepta_urls_validas() {
        // `/tmp/x` es absoluta en Unix pero no en Windows (falta la unidad).
        let absolute = if cfg!(windows) {
            "C:/tmp/archivo.txt"
        } else {
            "/tmp/archivo.txt"
        };
        let path = parse_reveal_url(&reveal_url(Path::new(absolute))).unwrap();
        assert_eq!(path, PathBuf::from(absolute));

        let other = if cfg!(windows) {
            "C:/a b.rs"
        } else {
            "/a b.rs"
        };
        assert_eq!(
            parse_reveal_url(&reveal_url(Path::new(other))).unwrap(),
            PathBuf::from(other)
        );
        // Se toleran mayúsculas en el esquema, una barra final y un fragmento.
        let url =
            reveal_url(Path::new(other)).replacen("bfind://reveal?", "BFIND://reveal/?", 1) + "#x";
        assert_eq!(parse_reveal_url(&url).unwrap(), PathBuf::from(other));

        // Rutas con comas, espacios y puntos en el nombre de archivo.
        let with_commas = if cfg!(windows) {
            r"C:\Users\demo\Downloads\2024. Internet of Things, ESP32, Raspberry Pi, and AWS.epub"
        } else {
            "/tmp/2024. Internet of Things, ESP32, Raspberry Pi, and AWS.epub"
        };
        let encoded = reveal_url(Path::new(with_commas));
        assert!(encoded.contains("%2C"), "las comas deben codificarse: {encoded}");
        assert_eq!(
            parse_reveal_url(&encoded).unwrap(),
            PathBuf::from(with_commas)
        );
    }

    #[test]
    fn rechaza_urls_maliciosas_o_invalidas() {
        assert!(parse_reveal_url("bfind://reveal").is_err(), "falta path");
        assert!(
            parse_reveal_url("bfind://open?path=/tmp").is_err(),
            "acción desconocida"
        );
        assert!(
            parse_reveal_url("https://reveal?path=/tmp").is_err(),
            "esquema ajeno"
        );
        assert!(
            parse_reveal_url("bfind://reveal?path=relativa.rs").is_err(),
            "ruta relativa"
        );
        assert!(
            parse_reveal_url("bfind://reveal?path=/etc/../etc/passwd").is_err(),
            "contiene .."
        );
        assert!(
            parse_reveal_url("bfind://reveal?path=/etc/%2e%2e/passwd").is_err(),
            "contiene .. codificado"
        );
        assert!(
            parse_reveal_url("bfind://reveal?path=C:/a/..%2Fb").is_err(),
            "contiene .. con separador codificado"
        );
        assert!(
            parse_reveal_url("bfind://reveal?path=/etc%00passwd").is_err(),
            "caracter nulo"
        );
        assert!(
            parse_reveal_url("bfind://reveal?path=/tmp/a%0Ab").is_err(),
            "salto de línea"
        );
        assert!(
            parse_reveal_url("bfind://reveal?path=/tmp/a%0Db").is_err(),
            "retorno de carro"
        );
        assert!(
            parse_reveal_url("bfind://reveal?path=/tmp/a%1Bb").is_err(),
            "escape ANSI"
        );
        assert!(
            parse_reveal_url("bfind://reveal?path=/tmp/ok&evil=1").is_err(),
            "parámetro extra no permitido"
        );
        assert!(
            parse_reveal_url("bfind://reveal?path=/tmp/ok&path=/tmp/otro").is_err(),
            "parámetro path duplicado"
        );
        assert!(
            parse_reveal_url("bfind://reveal?path=/tmp/a&whoami").is_err(),
            "parámetro malformado tras &"
        );
    }

    #[test]
    fn ruta_inexistente_no_se_revela() {
        let missing = std::env::temp_dir().join("bfind-no-existe-9f3a/archivo.txt");
        assert!(reveal_path(&missing).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn argumento_desktop_escapa_reservados() {
        assert_eq!(desktop_exec_arg("/usr/bin/bfind"), "/usr/bin/bfind");
        assert_eq!(desktop_exec_arg("/opt/a b/$x/bin"), "\"/opt/a b/\\$x/bin\"");
        assert_eq!(desktop_exec_arg("/opt/100%"), "/opt/100%%");
    }
}
