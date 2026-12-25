//! Pruebas de integración del binario `bfind` usando directorios temporales
//! aislados (`tempfile`) y `BFIND_DATA_DIR` para no tocar el índice real del usuario.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use serde_json::Value;
use tempfile::TempDir;

fn bfind_cmd(data_dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_bfind"));
    cmd.env("BFIND_DATA_DIR", data_dir);
    cmd
}

fn run_ok(cmd: &mut Command) -> String {
    let output = cmd.output().expect("no se pudo ejecutar bfind");
    assert!(
        output.status.success(),
        "fallo inesperado ({}):\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn run_err(cmd: &mut Command) -> Output {
    let output = cmd.output().expect("no se pudo ejecutar bfind");
    assert!(
        !output.status.success(),
        "se esperaba fallo pero tuvo éxito:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn parse_lines(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

#[test]
fn busqueda_insensible_a_mayusculas_tildes_y_case_sensitive() {
    let root = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    fs::write(root.path().join("información.pdf"), b"a").unwrap();
    fs::write(root.path().join("INFORMACION.txt"), b"b").unwrap();
    fs::write(root.path().join("niño.md"), b"c").unwrap();
    fs::write(root.path().join("NINO.md"), b"d").unwrap();
    fs::write(root.path().join("Main.rs"), b"e").unwrap();
    fs::write(root.path().join("main.rs"), b"f").unwrap();
    fs::write(root.path().join("αβγ_nota.txt"), b"g").unwrap();
    fs::write(root.path().join("straße.txt"), b"h").unwrap();

    // "informacion" encuentra ambas variantes con/sin tilde y mayúsculas
    let out = run_ok(
        bfind_cmd(data.path())
            .args(["informacion"])
            .arg(root.path()),
    );
    let lines = parse_lines(&out);
    assert_eq!(lines.len(), 2, "salida: {lines:?}");

    // "nino" encuentra "niño.md" y "NINO.md"
    let out = run_ok(bfind_cmd(data.path()).args(["nino"]).arg(root.path()));
    let lines = parse_lines(&out);
    assert_eq!(lines.len(), 2, "salida: {lines:?}");

    // --case-sensitive distingue mayúsculas (en sistemas con sensibilidad/en memoria)
    let out = run_ok(
        bfind_cmd(data.path())
            .args(["-s", "Main"])
            .arg(root.path())
            .arg("--paths-only"),
    );
    let lines = parse_lines(&out);
    assert_eq!(lines.len(), 1, "salida: {lines:?}");
    assert!(lines[0].ends_with("Main.rs"), "salida: {lines:?}");

    // Caracteres multibyte (griego, ß) no provocan panic
    let out = run_ok(bfind_cmd(data.path()).args(["γ"]).arg(root.path()));
    assert!(out.contains("αβγ_nota.txt"), "salida: {out:?}");
    let out = run_ok(bfind_cmd(data.path()).args(["a"]).arg(root.path()));
    assert!(out.contains("straße.txt"), "salida: {out:?}");
}

#[test]
fn expresiones_regulares_validas_e_invalidas() {
    let root = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    fs::write(root.path().join("IMG_2025.jpg"), b"1").unwrap();
    fs::write(root.path().join("IMG_2026.JPG"), b"2").unwrap();
    fs::write(root.path().join("IMG_20.jpg"), b"3").unwrap();
    fs::write(root.path().join("IMG_2025.jpg.bak"), b"4").unwrap();

    // Regex válida insensible a mayúsculas por defecto
    let out = run_ok(
        bfind_cmd(data.path())
            .args(["-r", r"^IMG_\d{4}\.jpg$"])
            .arg(root.path())
            .arg("--paths-only"),
    );
    assert_eq!(parse_lines(&out).len(), 2, "salida: {out}");

    // Regex válida sensible a mayúsculas
    let out = run_ok(
        bfind_cmd(data.path())
            .args(["-r", "-s", r"^IMG_\d{4}\.jpg$"])
            .arg(root.path())
            .arg("--paths-only"),
    );
    let lines = parse_lines(&out);
    assert_eq!(lines.len(), 1, "salida: {lines:?}");
    assert!(lines[0].ends_with("IMG_2025.jpg"));

    // Regex inválida devuelve error amigable y sin panic
    let output = run_err(
        bfind_cmd(data.path())
            .args(["-r", "[sin-cerrar"])
            .arg(root.path()),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.to_lowercase().contains("expresión regular inválida"),
        "stderr: {stderr}"
    );
    assert!(
        !stderr.contains("panicked"),
        "no debe hacer panic: {stderr}"
    );
}

#[test]
fn auto_indexado_incremental_reindex_no_index_status_y_prune() {
    let root = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let db_file = data.path().join("bfind.db");

    let file_a = root.path().join("alfa.txt");
    let file_b = root.path().join("beta.txt");
    let file_c = root.path().join("gamma.txt");
    fs::write(&file_a, b"hola").unwrap();

    // --no-index no crea bfind.db
    let out = run_ok(
        bfind_cmd(data.path())
            .args(["alfa"])
            .arg(root.path())
            .arg("--no-index"),
    );
    assert!(out.contains("alfa.txt"));
    assert!(!db_file.exists(), "--no-index no debe crear bfind.db");

    // Primera búsqueda normal auto-indexa y crea bfind.db
    let out = run_ok(bfind_cmd(data.path()).args(["alfa"]).arg(root.path()));
    assert!(out.contains("alfa.txt"));
    assert!(db_file.exists(), "el auto-indexado debe crear bfind.db");

    // index --status muestra la raíz
    let status = run_ok(bfind_cmd(data.path()).args(["index", "--status"]));
    assert!(status.contains("1 entradas"), "status: {status}");

    // Actualización incremental: añadir beta.txt, modificar alfa.txt y borrar gamma tras añadirla
    fs::write(&file_b, b"nuevo").unwrap();
    fs::write(&file_c, b"temporal").unwrap();
    let out = run_ok(bfind_cmd(data.path()).args([""]).arg(root.path()));
    assert!(out.contains("alfa.txt") && out.contains("beta.txt") && out.contains("gamma.txt"));

    // Modificar tamaño de alfa.txt y borrar gamma.txt
    fs::write(&file_a, b"contenido mucho mas largo").unwrap();
    fs::remove_file(&file_c).unwrap();
    let out = run_ok(
        bfind_cmd(data.path())
            .args([""])
            .arg(root.path())
            .arg("--json"),
    );
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(parsed["count"], 2, "json: {out}");
    let alfa = parsed["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "alfa.txt")
        .unwrap();
    assert_eq!(alfa["size"], b"contenido mucho mas largo".len() as u64);

    // --reindex reconstruye desde cero sin errores
    let out = run_ok(
        bfind_cmd(data.path())
            .args(["beta"])
            .arg(root.path())
            .arg("--reindex"),
    );
    assert!(out.contains("beta.txt"));

    // index --prune elimina la raíz si el directorio dejó de existir
    let ephemeral = TempDir::new().unwrap();
    fs::write(ephemeral.path().join("x.txt"), b"x").unwrap();
    run_ok(bfind_cmd(data.path()).arg("index").arg(ephemeral.path()));
    let ephemeral_path = ephemeral.path().to_path_buf();
    drop(ephemeral);
    assert!(!ephemeral_path.exists());
    let pruned = run_ok(bfind_cmd(data.path()).args(["index", "--prune"]));
    assert!(pruned.contains("Eliminadas 1 raíces"), "prune: {pruned}");
}

#[test]
fn filtros_ext_size_modified_y_reglas_ignore() {
    let root = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();

    fs::write(root.path().join("small.rs"), vec![b'x'; 10]).unwrap();
    fs::write(root.path().join("medium.rs"), vec![b'x'; 500]).unwrap();
    fs::write(root.path().join("big.toml"), vec![b'x'; 2000]).unwrap();
    let old_file = root.path().join("old.rs");
    fs::write(&old_file, vec![b'x'; 500]).unwrap();
    // Establecer fecha antigua (año 2020)
    let old_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_577_836_800);
    fs::File::options()
        .write(true)
        .open(&old_file)
        .unwrap()
        .set_modified(old_time)
        .unwrap();

    // Reglas de ignorado: .gitignore, .git, node_modules y oculto
    fs::write(root.path().join(".gitignore"), "ignored.log\n").unwrap();
    fs::write(root.path().join("ignored.log"), b"log").unwrap();
    fs::write(root.path().join(".hidden"), b"sec").unwrap();
    fs::create_dir_all(root.path().join(".git")).unwrap();
    fs::write(root.path().join(".git").join("HEAD"), b"ref").unwrap();
    fs::create_dir_all(root.path().join("node_modules")).unwrap();
    fs::write(root.path().join("node_modules").join("pkg.rs"), b"nm").unwrap();

    // --ext rs,toml + --min-size 100 + --max-size 1000
    let out = run_ok(
        bfind_cmd(data.path())
            .args([
                "",
                "--ext",
                "rs,toml",
                "--min-size",
                "100",
                "--max-size",
                "1000",
            ])
            .arg(root.path())
            .arg("--paths-only"),
    );
    let lines = parse_lines(&out);
    assert_eq!(lines.len(), 2, "salida: {lines:?}");

    // --modified 7d descarta old.rs
    let out = run_ok(
        bfind_cmd(data.path())
            .args(["", "--ext", "rs", "--modified", "7d"])
            .arg(root.path())
            .arg("--paths-only"),
    );
    let lines = parse_lines(&out);
    assert!(lines.iter().any(|l| l.ends_with("small.rs")));
    assert!(lines.iter().any(|l| l.ends_with("medium.rs")));
    assert!(!lines.iter().any(|l| l.ends_with("old.rs")));

    // --modified <2021-01-01 encuentra solo old.rs
    let out = run_ok(
        bfind_cmd(data.path())
            .args(["", "--ext", "rs", "--modified", "<2021-01-01"])
            .arg(root.path())
            .arg("--paths-only"),
    );
    let lines = parse_lines(&out);
    assert_eq!(lines.len(), 1, "salida: {lines:?}");
    assert!(lines[0].ends_with("old.rs"));

    // Por defecto se ignoran ignored.log, .hidden, .git y node_modules
    let default_out = run_ok(bfind_cmd(data.path()).args([""]).arg(root.path()));
    assert!(!default_out.contains("ignored.log"));
    assert!(!default_out.contains(".hidden"));
    assert!(!default_out.contains("HEAD"));
    assert!(!default_out.contains("pkg.rs"));

    // --no-ignore incluye ignored.log pero sigue omitiendo ocultos y ruidosas
    let no_ignore_out = run_ok(
        bfind_cmd(data.path())
            .args(["", "--no-ignore"])
            .arg(root.path()),
    );
    assert!(no_ignore_out.contains("ignored.log"));
    assert!(!no_ignore_out.contains(".hidden"));
    assert!(!no_ignore_out.contains("pkg.rs"));

    // --all incluye absolutamente todo
    let all_out = run_ok(bfind_cmd(data.path()).args(["", "--all"]).arg(root.path()));
    assert!(all_out.contains("ignored.log"));
    assert!(all_out.contains(".hidden"));
    assert!(all_out.contains("HEAD"));
    assert!(all_out.contains("pkg.rs"));
}

#[test]
fn duplicados_contenido_tamano_vacios_cache_y_exportacion() {
    let root = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();

    // Duplicados pequeños con distinto nombre
    fs::write(root.path().join("doc_uno.txt"), b"contenido identico 123").unwrap();
    fs::create_dir_all(root.path().join("sub")).unwrap();
    fs::write(
        root.path().join("sub").join("renombrado.bin"),
        b"contenido identico 123",
    )
    .unwrap();

    // Mismo tamaño pero distinto contenido -> NO duplicado
    fs::write(root.path().join("igual_tam_a.dat"), b"AAAAAA").unwrap();
    fs::write(root.path().join("igual_tam_b.dat"), b"BBBBBB").unwrap();

    // Archivos vacíos -> omitidos por defecto (min_size = 1)
    fs::write(root.path().join("vacio1.tmp"), b"").unwrap();
    fs::write(root.path().join("vacio2.tmp"), b"").unwrap();

    // Archivos > 128 KiB con mismo inicio y fin pero distinto centro -> NO duplicado
    let mut mid_a = vec![b'X'; 200_000];
    let mut mid_b = vec![b'X'; 200_000];
    mid_b[100_000] = b'Y';
    fs::write(root.path().join("grande_a.bin"), &mid_a).unwrap();
    fs::write(root.path().join("grande_b.bin"), &mid_b).unwrap();

    // Archivos > 128 KiB realmente idénticos -> SÍ duplicado
    mid_a[100_000] = b'Z';
    fs::write(root.path().join("grande_dup1.bin"), &mid_a).unwrap();
    fs::write(root.path().join("grande_dup2.bin"), &mid_a).unwrap();

    // Ejecución 1: --export json
    let json_out = data.path().join("dups.json");
    run_ok(
        bfind_cmd(data.path())
            .args(["dup"])
            .arg(root.path())
            .args(["--export", "json", "--out"])
            .arg(&json_out),
    );
    let parsed: Value =
        serde_json::from_str(&fs::read_to_string(&json_out).unwrap()).expect("JSON válido");
    assert_eq!(parsed["total_grupos"], 2, "json: {parsed}");
    assert_eq!(parsed["archivos_duplicados"], 4, "json: {parsed}");
    assert_eq!(
        parsed["espacio_recuperable"],
        200_000u64 + b"contenido identico 123".len() as u64
    );

    // Ejecución 2: la caché de hashes debe reutilizarse
    let json_stdout = run_ok(
        bfind_cmd(data.path())
            .args(["dup"])
            .arg(root.path())
            .arg("--json"),
    );
    let parsed2: Value = serde_json::from_str(&json_stdout).unwrap();
    assert_eq!(parsed2["total_grupos"], 2, "regresión caché: {parsed2}");
    assert_eq!(
        parsed2["archivos_duplicados"], 4,
        "regresión caché: {parsed2}"
    );
    assert!(
        parsed2["hashes_en_cache"].as_u64().unwrap() >= 2,
        "debería reutilizar caché: {parsed2}"
    );

    // Con --min-size 0 sí aparecen los archivos vacíos como grupo
    let with_empty = run_ok(bfind_cmd(data.path()).args(["dup"]).arg(root.path()).args([
        "--min-size",
        "0",
        "--json",
    ]));
    let parsed_empty: Value = serde_json::from_str(&with_empty).unwrap();
    assert_eq!(parsed_empty["total_grupos"], 3, "json: {parsed_empty}");

    // Exportación CSV válida y sin falsos positivos de archivos >128 KiB
    let csv_out = run_ok(
        bfind_cmd(data.path())
            .args(["dup"])
            .arg(root.path())
            .args(["--export", "csv"]),
    );
    let csv_lines: Vec<&str> = csv_out.lines().collect();
    assert_eq!(csv_lines[0], "grupo,hash,tamano,ruta,tipo");
    assert_eq!(csv_lines.len(), 5, "csv: {csv_out}"); // cabecera + 4 filas
    assert!(
        !csv_out.contains("grande_a.bin"),
        "falso positivo en caché: {csv_out}"
    );
    assert!(
        !csv_out.contains("grande_b.bin"),
        "falso positivo en caché: {csv_out}"
    );
    for row in &csv_lines[1..] {
        assert!(row.split(',').count() >= 4, "fila CSV inválida: {row}");
        assert!(row.ends_with(",identico"), "tipo esperado: {row}");
    }
}

/// ZIP mínimo sin compresión (suficiente para simular un EPUB en las pruebas).
fn zip_bytes(entries: &[(&str, &[u8])], dos_time: u16) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }
    let (mut out, mut central) = (Vec::new(), Vec::new());
    for (name, data) in entries {
        let common = |v: &mut Vec<u8>| {
            for field in [20u16, 0, 0, dos_time, 0x5B21] {
                v.extend_from_slice(&field.to_le_bytes());
            }
            v.extend_from_slice(&crc32(data).to_le_bytes());
            v.extend_from_slice(&(data.len() as u32).to_le_bytes());
            v.extend_from_slice(&(data.len() as u32).to_le_bytes());
            v.extend_from_slice(&(name.len() as u16).to_le_bytes());
            v.extend_from_slice(&0u16.to_le_bytes());
        };
        let offset = out.len() as u32;
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        common(&mut out);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        common(&mut central);
        central.extend_from_slice(&[0u8; 6]); // comentario, disco, atributos internos
        central.extend_from_slice(&0u32.to_le_bytes()); // atributos externos
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[test]
fn duplicados_epub_equivalentes_por_contenido_interno() {
    let root = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let mimetype: &[u8] = b"application/epub+zip";
    let chapter: &[u8] = b"<html><body><p>Secure AI Agents</p></body></html>";
    // El mismo libro abierto en el visor de Calibre en dos momentos distintos.
    let first = zip_bytes(
        &[
            ("mimetype", mimetype),
            ("OEBPS/c1.xhtml", chapter),
            ("META-INF/calibre_bookmarks.txt", b"timestamp: 2026-12-25T17:01:44.079327"),
        ],
        0x6000,
    );
    let second = zip_bytes(
        &[
            ("mimetype", mimetype),
            ("OEBPS/c1.xhtml", chapter),
            ("META-INF/calibre_bookmarks.txt", b"timestamp: 2026-12-25T17:01:58.389062"),
        ],
        0x6100,
    );
    assert_eq!(first.len(), second.len());
    assert_ne!(first, second);
    fs::write(root.path().join("Libro in Python.epub"), &first).unwrap();
    fs::write(root.path().join("Libro.epub"), &second).unwrap();

    // Por defecto: un grupo «equivalente».
    let out = run_ok(bfind_cmd(data.path()).args(["dup"]).arg(root.path()).arg("--json"));
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(parsed["total_grupos"], 1, "json: {parsed}");
    assert_eq!(parsed["contenedores_zip_comparados"], 2, "json: {parsed}");
    assert_eq!(parsed["grupos"][0]["tipo"], "equivalente", "json: {parsed}");
    assert_eq!(parsed["grupos"][0]["archivos"].as_array().unwrap().len(), 2);
    assert_eq!(parsed["espacio_recuperable"], first.len() as u64);

    // Salida de texto: indica que son equivalentes y el tipo de hash.
    let text = run_ok(bfind_cmd(data.path()).args(["dup"]).arg(root.path()));
    assert!(text.contains("equivalentes") && text.contains("zip-crc:"), "{text}");

    // Con --exact no son duplicados.
    let exact = run_ok(
        bfind_cmd(data.path())
            .args(["dup", "--exact", "--json"])
            .arg(root.path()),
    );
    let parsed_exact: Value = serde_json::from_str(&exact).unwrap();
    assert_eq!(parsed_exact["total_grupos"], 0, "json: {parsed_exact}");
    assert_eq!(parsed_exact["contenedores_zip_comparados"], 0);
}

#[test]
fn enlaces_json_y_desactivacion_sin_tty() {
    let root = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    fs::write(root.path().join("mi diseño ñ #1.txt"), b"ok").unwrap();

    // Salida no TTY (tubería): no debe emitir secuencias OSC 8 ni ANSI
    let out = run_ok(
        bfind_cmd(data.path())
            .args(["diseno"])
            .arg(root.path())
            .args(["--links", "protocol"]),
    );
    assert!(
        !out.contains("\x1b]8;;"),
        "sin TTY no debe emitir OSC 8: {out:?}"
    );
    assert!(
        !out.contains("\x1b["),
        "sin TTY no debe emitir ANSI: {out:?}"
    );

    // --no-links explícito tampoco emite OSC 8
    let out = run_ok(
        bfind_cmd(data.path())
            .args(["diseno"])
            .arg(root.path())
            .arg("--no-links"),
    );
    assert!(!out.contains("\x1b]8;;"));

    // --json devuelve JSON parseable y sin códigos de escape
    let out = run_ok(
        bfind_cmd(data.path())
            .args(["diseno"])
            .arg(root.path())
            .arg("--json"),
    );
    assert!(!out.contains("\x1b"));
    let parsed: Value = serde_json::from_str(&out).expect("JSON válido");
    assert_eq!(parsed["count"], 1);
    assert_eq!(parsed["results"][0]["name"], "mi diseño ñ #1.txt");
    assert!(parsed["results"][0]["link"].is_null());

    // --paths-only devuelve una sola ruta absoluta
    let out = run_ok(
        bfind_cmd(data.path())
            .args(["diseno"])
            .arg(root.path())
            .arg("--paths-only"),
    );
    let lines = parse_lines(&out);
    assert_eq!(lines.len(), 1);
    assert!(Path::new(&lines[0]).is_absolute());
}

#[test]
fn reveal_rechaza_urls_maliciosas_e_inexistentes() {
    let data = TempDir::new().unwrap();
    let payloads = [
        "not-a-url",
        "http://reveal?path=/tmp/a",
        "bfind://exec?path=/tmp/a",
        "bfind://reveal",
        "bfind://reveal?path=relativa/a.txt",
        "bfind://reveal?path=/tmp/../etc/passwd",
        "bfind://reveal?path=/tmp/%2e%2e/etc/passwd",
        "bfind://reveal?path=/tmp/a%00b",
        "bfind://reveal?path=/tmp/a%0Ab",
        "bfind://reveal?path=/tmp/a%1Bb",
        "bfind://reveal?path=C:/tmp/a&calc.exe",
        "bfind://reveal?path=C:/tmp/a;whoami",
        "bfind://reveal?path=C:/tmp/a|id",
        "bfind://reveal?path=C:/tmp/a%22b",
        "bfind://reveal?path=C:/no-existe-bfind-qa-9999/archivo.txt",
    ];
    for payload in payloads {
        let output = run_err(bfind_cmd(data.path()).args(["reveal", payload]));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("panicked"),
            "panic con payload {payload}: {stderr}"
        );
    }
}

#[test]
fn ayuda_incluye_ejemplos_e_interactivo_sin_tty_falla_limpio() {
    let data = TempDir::new().unwrap();
    let help = run_ok(bfind_cmd(data.path()).arg("--help"));
    assert!(help.contains("EJEMPLOS:"), "--help debe incluir ejemplos");

    let dup_help = run_ok(bfind_cmd(data.path()).args(["dup", "--help"]));
    assert!(
        dup_help.contains("--export")
            && dup_help.contains("--min-size")
            && dup_help.contains("EJEMPLOS:"),
        "dup --help incompleto: {dup_help}"
    );
    let index_help = run_ok(bfind_cmd(data.path()).args(["index", "--help"]));
    assert!(index_help.contains("--status") && index_help.contains("--prune"));
    let reveal_help = run_ok(bfind_cmd(data.path()).args(["reveal", "--help"]));
    assert!(reveal_help.contains("URL"));

    let root = TempDir::new().unwrap();
    let output = run_err(bfind_cmd(data.path()).args(["-i"]).arg(root.path()));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("terminal"), "stderr: {stderr}");
    assert!(!stderr.contains("panicked"));
}
