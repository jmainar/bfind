//! Normalización de texto para búsquedas insensibles a mayúsculas y tildes.
//!
//! La clave del índice almacena el nombre ya "plano" (`name_norm`), y la búsqueda
//! por defecto compara la consulta plana contra ese nombre plano.

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::canonical_combining_class;

/// Devuelve la versión plana de `text`: sin tildes ni diacríticos y en minúsculas.
///
/// Ejemplos: `"Informática 2025"` → `"informatica 2025"`, `"Ñandú"` → `"nandu"`.
pub fn normalize(text: &str) -> String {
    normalize_map(text).0
}

/// Igual que [`normalize`], pero además devuelve un mapa que relaciona cada carácter
/// del texto plano con el índice de bytes (en el texto original) del carácter que lo originó.
/// Se usa para resaltar coincidencias sobre el nombre original.
pub fn normalize_map(text: &str) -> (String, Vec<usize>) {
    let mut flat = String::with_capacity(text.len());
    let mut map = Vec::with_capacity(text.len());

    for (byte_idx, ch) in text.char_indices() {
        // Descomposición de compatibilidad (NFKD): "é" → "e" + U+0301, "ﬁ" → "f" + "i".
        for decomposed in ch.to_string().nfkd() {
            if is_mark(decomposed) {
                continue;
            }
            // La minúscula puede generar varios caracteres (p. ej. "İ" → "i" + punto);
            // el punto combinante también se descarta.
            for lower in decomposed.to_lowercase() {
                if is_mark(lower) {
                    continue;
                }
                flat.push(lower);
                map.push(byte_idx);
            }
        }
    }

    (flat, map)
}

/// `true` si el carácter es una marca combinante (tilde, diéresis, virgulilla...).
fn is_mark(ch: char) -> bool {
    canonical_combining_class(ch) != 0
}

/// Convierte los límites de un rango sobre el texto plano a un rango de bytes
/// sobre el texto original, usando el mapa producido por [`normalize_map`].
///
/// `start`/`end` son índices en *caracteres* del texto plano.
pub fn map_range(
    map: &[usize],
    original: &str,
    start: usize,
    end: usize,
) -> Option<std::ops::Range<usize>> {
    if start >= end || end > map.len() {
        return None;
    }
    let first = *map.get(start)?;
    let last_char_start = *map.get(end - 1)?;
    let last_char_len = original[last_char_start..].chars().next()?.len_utf8();
    Some(first..last_char_start + last_char_len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quita_tildes_y_minusculas() {
        assert_eq!(normalize("Informática ÁGIL"), "informatica agil");
        assert_eq!(normalize("Ñandú!"), "nandu!");
        assert_eq!(normalize("Çedilla"), "cedilla");
    }

    #[test]
    fn texto_sin_cambios() {
        assert_eq!(normalize("main.rs"), "main.rs");
        assert_eq!(normalize(""), "");
    }

    #[test]
    fn mapa_apunta_al_texto_original() {
        let original = "aÉb";
        let (flat, map) = normalize_map(original);
        assert_eq!(flat, "aeb");
        assert_eq!(map, vec![0, 1, 3]);
        // "e" (índice 1 en plano) corresponde al byte 1..3 del original ("É" ocupa 2 bytes).
        assert_eq!(map_range(&map, original, 1, 2), Some(1..3));
    }
}
