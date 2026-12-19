//! The steps of `colibri-clap build`.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::BuildOptions;
use crate::cargo_project::{self, LIB_RS};
use crate::gates;

/// The interface the processor of a plugin implements, with the methods the host calls: the role
/// of `process` is 1 and the role of `reset` 2 (`colibri-clap-host`'s `ROLE_*`).
pub const IMPLEMENTS: &str = "Processor:process,reset";

/// How many iterations a loop of unknown trip count is taken to run in the budget estimate: the
/// channel loops of a plugin (at most 64 channels).
pub const UNKNOWN_TRIP: &str = "64";

/// The name of the package in `DIR/colibri.toml`, else the folder's name.
pub fn package_stem(dir: &Path) -> Result<String, String> {
    if let Ok(text) = std::fs::read_to_string(dir.join("colibri.toml"))
        && let Some(name) = package_name(&text)
    {
        return Ok(name);
    }
    let dir = dir
        .canonicalize()
        .map_err(|e| format!("cannot read `{}`: {e}", dir.display()))?;
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| "the package folder has no name".to_string())
}

/// `name = "..."` of the `[package]` table.
pub fn package_name(toml: &str) -> Option<String> {
    let mut in_package = false;
    for line in toml.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
        } else if in_package && let Some(rest) = line.strip_prefix("name") {
            let rest = rest.trim_start().strip_prefix('=')?.trim();
            let rest = rest.strip_prefix('"')?;
            return Some(rest[..rest.find('"')?].to_string());
        }
    }
    None
}

fn run(cmd: &mut Command, what: &str) -> Result<(), String> {
    eprintln!("$ {cmd:?}");
    let status = cmd
        .status()
        .map_err(|e| format!("cannot run {what}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{what} failed ({status})"))
    }
}

fn output(cmd: &mut Command, what: &str) -> Result<String, String> {
    let out = cmd
        .output()
        .map_err(|e| format!("cannot run {what}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{what} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Writes a file only when its text changes, so that cargo does not rebuild for nothing.
fn write_if_changed(path: &Path, text: &str) -> Result<(), String> {
    if std::fs::read_to_string(path).is_ok_and(|old| old == text) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create `{}`: {e}", parent.display()))?;
    }
    std::fs::write(path, text).map_err(|e| format!("cannot write `{}`: {e}", path.display()))
}

fn host_crate_dir(opts: &BuildOptions) -> Result<PathBuf, String> {
    let dir = match &opts.host_crate {
        Some(d) => d.clone(),
        None => PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../colibri-clap-host"),
    };
    dir.canonicalize().map_err(|_| {
        format!(
            "the colibri-clap-host crate is not at `{}`; give its folder with --host-crate",
            dir.display()
        )
    })
}

/// Builds the plugin.
pub fn build(opts: &BuildOptions) -> Result<(), String> {
    if !cfg!(target_os = "linux") {
        return Err("this version of colibri-clap builds plugins on Linux only".to_string());
    }
    if !opts.dir.join("colibri.toml").is_file() && !opts.dir.join("main.colibri").is_file() {
        return Err(format!(
            "`{}` is not a Colibri package (no colibri.toml or main.colibri)",
            opts.dir.display()
        ));
    }
    let stem = package_stem(&opts.dir)?;
    let work = match &opts.work {
        Some(w) => w.clone(),
        None => opts.dir.join("target").join("colibri-clap"),
    };
    std::fs::create_dir_all(&work)
        .map_err(|e| format!("cannot create `{}`: {e}", work.display()))?;
    let work = work.canonicalize().map_err(|e| e.to_string())?;
    let object = work.join(format!("{stem}.o"));
    let pack = work.join(format!("{stem}.pack"));

    // 1. the compiled audio code
    let mut rt = Command::new(&opts.colibri);
    rt.arg("build-rt")
        .arg(&opts.dir)
        .args(["--implements", IMPLEMENTS])
        .arg("--object")
        .arg(&object)
        .arg("--pack")
        .arg(&pack)
        .arg("--release")
        .args(["--native", "off"]);
    if !opts
        .rt_args
        .iter()
        .any(|a| a.starts_with("--budget-unknown-trip"))
    {
        rt.args(["--budget-unknown-trip", UNKNOWN_TRIP]);
    }
    rt.args(&opts.rt_args);
    run(&mut rt, "`colibri build-rt`")?;

    // 2. the object's gate
    let nm = output(Command::new("nm").arg("-u").arg(&object), "`nm`")?;
    gates::check_object(&gates::undefined_symbols(&nm))?;

    // 3. the cdylib
    let name = cargo_project::crate_name(&stem);
    let host = host_crate_dir(opts)?;
    let project = work.join("cdylib");
    write_if_changed(
        &project.join("Cargo.toml"),
        &cargo_project::manifest(&name, &host),
    )?;
    write_if_changed(&project.join("src").join("lib.rs"), LIB_RS)?;
    write_if_changed(&project.join("build.rs"), &cargo_project::build_rs(&object))?;
    let lock = project.join("Cargo.lock");
    if !lock.exists() {
        // Start from the lock of this repository's workspace: the same versions of clack and
        // the rest as the ones its tests ran with.
        let ws_lock = host.join("../../Cargo.lock");
        if ws_lock.is_file() {
            let _ = std::fs::copy(&ws_lock, &lock);
        }
    }
    let flags: Vec<(&str, String)> = [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
    ]
    .iter()
    .filter_map(|n| std::env::var(n).ok().map(|v| (*n, v)))
    .collect();
    gates::check_panic_flags(&flags)?;
    let target = match (
        &opts.target_dir,
        std::env::var_os("COLIBRI_CLAP_TARGET_DIR"),
    ) {
        (Some(t), _) => t.clone(),
        (None, Some(t)) if !t.is_empty() => PathBuf::from(t),
        _ => work.join("target"),
    };
    std::fs::create_dir_all(&target)
        .map_err(|e| format!("cannot create `{}`: {e}", target.display()))?;
    let target = target.canonicalize().map_err(|e| e.to_string())?;
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let mut build = Command::new(cargo);
    build
        .args(["build", "--release", "--manifest-path"])
        .arg(project.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target)
        .env_remove("CARGO_TARGET_DIR");
    run(&mut build, "`cargo build` of the plugin library")?;
    let library = target.join("release").join(format!("lib{name}.so"));
    if !library.is_file() {
        return Err(format!("cargo did not make `{}`", library.display()));
    }

    // 4. the library's gate
    let nm = output(
        Command::new("nm")
            .args(["-D", "--defined-only"])
            .arg(&library),
        "`nm`",
    )?;
    gates::check_exports(&gates::dynamic_exports(&nm))?;

    // 5. the program, appended to the library
    if let Some(parent) = opts.out.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create `{}`: {e}", parent.display()))?;
    }
    let mut lib = Command::new(&opts.colibri);
    lib.arg("build")
        .arg(&opts.dir)
        .arg("--lib")
        .arg("--runner")
        .arg(&library)
        .arg("-o")
        .arg(&opts.out)
        .arg("--release")
        .args(["--native", "off"]);
    run(&mut lib, "`colibri build --lib`")?;
    eprintln!("colibri-clap: wrote {}", opts.out.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_package_name_is_read() {
        let t = "[dependencies]\nname = \"no\"\n[package]\nname = \"gain\"\nversion = \"1\"\n";
        assert_eq!(package_name(t).as_deref(), Some("gain"));
        assert_eq!(package_name("[package]\nversion = \"1\"\n"), None);
    }
}
