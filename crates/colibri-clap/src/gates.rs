//! The checks the build makes of what it produced (real-time design 7.4 and 9.4): they are
//! about the text `nm` prints and the flags cargo builds with, so they are plain functions of
//! that text.

/// The undefined symbols in the output of `nm -u` on an object file.
pub fn undefined_symbols(nm_output: &str) -> Vec<String> {
    nm_output
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            match (parts.next(), parts.next(), parts.next()) {
                (Some("U"), Some(name), None) => Some(name.to_string()),
                (Some(_addr), Some("U"), Some(name)) => Some(name.to_string()),
                _ => None,
            }
        })
        .collect()
}

/// The object must have none: compiled code reaches the runtime only through the table in the
/// block.
pub fn check_object(undefined: &[String]) -> Result<(), String> {
    if undefined.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "the object of the compiled code has undefined symbols ({}): compiled code may reach the runtime only through the table in the IoBlock",
            undefined.join(", ")
        ))
    }
}

/// The names `nm -D --defined-only` lists for a shared library.
pub fn dynamic_exports(nm_output: &str) -> Vec<String> {
    nm_output
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            match parts.as_slice() {
                [_, _, name] | [_, name] => {
                    Some(name.split('@').next().unwrap_or(name).to_string())
                }
                _ => None,
            }
        })
        .collect()
}

/// The library exports `clap_entry` and nothing else: a plugin must not put its symbols (the
/// object's, the runtime's) in the host's namespace.
pub fn check_exports(exports: &[String]) -> Result<(), String> {
    if !exports.iter().any(|e| e == "clap_entry") {
        return Err("the plugin library does not export `clap_entry`".to_string());
    }
    let extra: Vec<&String> = exports.iter().filter(|e| *e != "clap_entry").collect();
    if extra.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "the plugin library exports more than `clap_entry`: {}",
            extra
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }
}

/// Panics must unwind (the shims catch them): no flag of the environment may say otherwise.
pub fn check_panic_flags(rustflags: &[(&str, String)]) -> Result<(), String> {
    for (name, value) in rustflags {
        let flat = value.replace('\u{1f}', " ");
        if flat.contains("panic=abort") || flat.contains("panic = abort") {
            return Err(format!(
                "{name} sets `-C panic=abort`: a plugin needs panic = \"unwind\", so that a panic in a shim is caught instead of ending the host"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undefined_symbols_are_read_from_nm() {
        let out = "                 U malloc\n                 U free\n0000000000000000 T f\n";
        assert_eq!(undefined_symbols(out), vec!["malloc", "free"]);
        assert!(undefined_symbols("0000000000000000 T colibri_object\n").is_empty());
        assert!(undefined_symbols("").is_empty());
        assert_eq!(undefined_symbols("U x\n"), vec!["x"]);
    }

    #[test]
    fn an_object_with_an_undefined_symbol_is_refused() {
        assert!(check_object(&[]).is_ok());
        let e = check_object(&["memcpy".to_string()]).unwrap_err();
        assert!(e.contains("memcpy"));
    }

    #[test]
    fn exports_are_read_from_nm() {
        let out = "0000000000012340 D clap_entry\n0000000000001000 T _init\n";
        assert_eq!(dynamic_exports(out), vec!["clap_entry", "_init"]);
        assert_eq!(
            dynamic_exports("0000000000012340 D clap_entry@@VER\n"),
            vec!["clap_entry"]
        );
    }

    #[test]
    fn only_clap_entry_may_be_exported() {
        assert!(check_exports(&["clap_entry".to_string()]).is_ok());
        assert!(check_exports(&[]).is_err());
        let e =
            check_exports(&["clap_entry".to_string(), "colibri_object".to_string()]).unwrap_err();
        assert!(e.contains("colibri_object"));
    }

    #[test]
    fn panic_abort_is_refused() {
        assert!(check_panic_flags(&[("RUSTFLAGS", "-C opt-level=3".to_string())]).is_ok());
        let e = check_panic_flags(&[("RUSTFLAGS", "-C panic=abort".to_string())]).unwrap_err();
        assert!(e.contains("RUSTFLAGS"));
        assert!(
            check_panic_flags(&[("CARGO_ENCODED_RUSTFLAGS", "-C\u{1f}panic=abort".to_string())])
                .is_err()
        );
    }
}
