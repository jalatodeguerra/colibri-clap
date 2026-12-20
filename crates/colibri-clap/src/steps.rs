//! The steps of `colibri-clap build`.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::BuildOptions;
use crate::cargo_project::{self, LIB_RS};
use crate::gates;

/// The interface the processor of a plugin implements (qualified: it is the clap package's, not
/// one of the entry file's), with the methods the host calls: the role
/// of `process` is 1 and the role of `reset` 2 (`colibri-clap-host`'s `ROLE_*`).
pub const IMPLEMENTS: &str = "clap.Processor:process,reset";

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
    if opts.alloc_audit {
        rt.arg("--rt-audit");
    }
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
        &cargo_project::manifest(&name, &host, opts.alloc_audit)?,
    )?;
    write_if_changed(&project.join("src").join("lib.rs"), LIB_RS)?;
    write_if_changed(
        &project.join("build.rs"),
        &cargo_project::build_rs(&object)?,
    )?;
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

    // 6. the program in the file is the one the object was compiled from
    check_program_of_file(&object, &opts.out)?;
    eprintln!("colibri-clap: wrote {}", opts.out.display());
    Ok(())
}

/// The bytes of the `colibri_object` record in a relocatable ELF64 object (little-endian: the
/// targets `colibri build-rt` makes on Linux). The code slots in it are not relocated yet; the
/// header, the program hash, the options and the shim table, which the check reads, are final.
pub fn object_record(elf: &[u8]) -> Result<&[u8], String> {
    fn u16_at(b: &[u8], at: usize) -> Option<usize> {
        Some(u16::from_le_bytes(b.get(at..at.checked_add(2)?)?.try_into().ok()?).into())
    }
    fn u32_at(b: &[u8], at: usize) -> Option<usize> {
        usize::try_from(u32::from_le_bytes(
            b.get(at..at.checked_add(4)?)?.try_into().ok()?,
        ))
        .ok()
    }
    fn u64_at(b: &[u8], at: usize) -> Option<usize> {
        usize::try_from(u64::from_le_bytes(
            b.get(at..at.checked_add(8)?)?.try_into().ok()?,
        ))
        .ok()
    }
    let bad = || "the object file is not a little-endian ELF64 file this tool can read".to_string();
    if elf.get(..6) != Some(&[0x7f, b'E', b'L', b'F', 2, 1][..]) {
        return Err(bad());
    }
    let (shoff, shentsize, shnum) = (
        u64_at(elf, 0x28).ok_or_else(bad)?,
        u16_at(elf, 0x3a).ok_or_else(bad)?,
        u16_at(elf, 0x3c).ok_or_else(bad)?,
    );
    let section = |i: usize| -> Option<(usize, usize, usize, usize)> {
        let h = shoff.checked_add(i.checked_mul(shentsize)?)?;
        // (type, file offset, size, link)
        Some((
            u32_at(elf, h.checked_add(4)?)?,
            u64_at(elf, h.checked_add(24)?)?,
            u64_at(elf, h.checked_add(32)?)?,
            u32_at(elf, h.checked_add(40)?)?,
        ))
    };
    for i in 0..shnum {
        let Some((2, off, size, link)) = section(i) else {
            continue;
        };
        let (_, str_off, str_size, _) = section(link).ok_or_else(bad)?;
        let strtab = elf
            .get(str_off..str_off.checked_add(str_size).ok_or_else(bad)?)
            .ok_or_else(bad)?;
        for sym in 0..size / 24 {
            let at = sym
                .checked_mul(24)
                .and_then(|d| off.checked_add(d))
                .ok_or_else(bad)?;
            let name = u32_at(elf, at).ok_or_else(bad)?;
            let rest = strtab.get(name..).ok_or_else(bad)?;
            if rest.get(..14) != Some(&b"colibri_object"[..]) || rest.get(14) != Some(&0) {
                continue;
            }
            let (shndx, value, len) = (
                u16_at(elf, at.checked_add(6).ok_or_else(bad)?).ok_or_else(bad)?,
                u64_at(elf, at.checked_add(8).ok_or_else(bad)?).ok_or_else(bad)?,
                u64_at(elf, at.checked_add(16).ok_or_else(bad)?).ok_or_else(bad)?,
            );
            let (kind, sec_off, sec_size, _) = section(shndx).ok_or_else(bad)?;
            // 8 is SHT_NOBITS: no bytes in the file
            let end = value.checked_add(len).filter(|&end| end <= sec_size);
            let (Some(end), false) = (end, kind == 8) else {
                return Err(bad());
            };
            let (from, to) = (sec_off.checked_add(value), sec_off.checked_add(end));
            return from
                .zip(to)
                .and_then(|(from, to)| elf.get(from..to))
                .ok_or_else(bad);
        }
    }
    Err("the object file has no `colibri_object` symbol".to_string())
}

/// Checks that the program `program_bytes` (the head of a pack) is the one the object `record`
/// was compiled from, the way the plugin's runtime will when it loads the file: the same hash of
/// the pack, this `colibri`'s version and layout, and the options and shim table of the record.
pub fn check_program(record: &[u8], program_bytes: &[u8]) -> Result<(), String> {
    let view = colibri_rt_abi::object::ObjectView::parse(record)
        .map_err(|e| format!("the object's record is damaged: {e}"))?;
    let id = colibri_runtime::program_id(program_bytes)
        .map_err(|e| format!("cannot compute the program's id: {e}"))?;
    view.check_program(&id, false).map_err(|e| {
        format!(
            "the program in the plugin file is not the one the object was compiled from ({e}): the plugin would refuse to activate. A `colibri` of another version than this tool's (`colibri-rev.txt`), or options given to `colibri build-rt` after `--` that `colibri build --lib` does not get, can do this"
        )
    })
}

/// [`check_program`] for a built plugin file and the object it was linked with.
fn check_program_of_file(object: &Path, plugin: &Path) -> Result<(), String> {
    let elf =
        std::fs::read(object).map_err(|e| format!("cannot read `{}`: {e}", object.display()))?;
    let record = object_record(&elf)?;
    let (pack, _assets) = colibri_pack::read_path(plugin)
        .map_err(|e| {
            format!(
                "cannot read the program back from `{}`: {e}",
                plugin.display()
            )
        })?
        .ok_or_else(|| format!("`{}` holds no program", plugin.display()))?;
    check_program(record, &pack.program_bytes()?)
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

    use colibri_rt_abi::hash::{BuildOptions, OPTIONS_LEN};
    use colibri_rt_abi::object::{BlobParts, build_blob, encode_shim_table};

    /// A record for a program whose pack head is `program`, as `build-rt` would hash it.
    fn record_for(program: &[u8]) -> Vec<u8> {
        let options: [u8; OPTIONS_LEN] = BuildOptions {
            budget: false,
            vectorize: false,
            inline: 0,
            promote: false,
            tsan: false,
            rt_audit: false,
            runtime_stack: 0,
            policy: [0; 32],
        }
        .encode();
        let shims = encode_shim_table(&[]).unwrap();
        let id = colibri_runtime::program_id(program).unwrap();
        build_blob(&BlobParts {
            layout_hash: id.layout_hash,
            layout: b"x",
            program_hash: &id.hash(&options, &shims),
            entries: &[],
            fns: &[],
            stack_bound: 0,
            largest_frame: 0,
            options: &options,
            literals: &[],
            plan: &[],
            shims: &shims,
            slots: [0; colibri_rt_abi::object::SLOT_MASK_WORDS],
        })
        .unwrap()
        .0
    }

    #[test]
    fn the_program_in_the_file_must_be_the_one_the_object_was_built_from() {
        let record = record_for(b"program A");
        assert_eq!(check_program(&record, b"program A"), Ok(()));
        let e = check_program(&record, b"program B").unwrap_err();
        assert!(
            e.contains("not the one the object was compiled from"),
            "{e}"
        );
        assert!(check_program(b"junk", b"program A").is_err());
    }

    /// A relocatable ELF64 file with one data section holding `data` and a symbol named `name`
    /// for `data[at..at + len]`.
    fn elf_with(name: &str, data: &[u8], at: u64, len: u64) -> Vec<u8> {
        let mut strtab = vec![0u8];
        strtab.extend_from_slice(name.as_bytes());
        strtab.push(0);
        let mut symtab = vec![0u8; 24]; // the null symbol
        symtab.extend_from_slice(&1u32.to_le_bytes()); // st_name
        symtab.extend_from_slice(&[0x11, 0]); // st_info, st_other
        symtab.extend_from_slice(&1u16.to_le_bytes()); // st_shndx: section 1
        symtab.extend_from_slice(&at.to_le_bytes());
        symtab.extend_from_slice(&len.to_le_bytes());
        let mut out = vec![0u8; 64];
        out[..6].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1]);
        let place = |out: &mut Vec<u8>, bytes: &[u8]| {
            let off = out.len() as u64;
            out.extend_from_slice(bytes);
            off
        };
        let data_off = place(&mut out, data);
        let sym_off = place(&mut out, &symtab);
        let str_off = place(&mut out, &strtab);
        while !out.len().is_multiple_of(8) {
            out.push(0);
        }
        let shoff = out.len() as u64;
        let header = |kind: u32, off: u64, size: u64, link: u32| {
            let mut h = vec![0u8; 64];
            h[4..8].copy_from_slice(&kind.to_le_bytes());
            h[24..32].copy_from_slice(&off.to_le_bytes());
            h[32..40].copy_from_slice(&size.to_le_bytes());
            h[40..44].copy_from_slice(&link.to_le_bytes());
            h
        };
        out.extend(vec![0u8; 64]); // section 0
        out.extend(header(1, data_off, data.len() as u64, 0));
        out.extend(header(2, sym_off, symtab.len() as u64, 3));
        out.extend(header(3, str_off, strtab.len() as u64, 0));
        out[0x28..0x30].copy_from_slice(&shoff.to_le_bytes());
        out[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
        out[0x3c..0x3e].copy_from_slice(&4u16.to_le_bytes());
        out
    }

    #[test]
    fn the_record_is_found_by_its_symbol_in_an_elf_object() {
        let elf = elf_with("colibri_object", b"..RECORD..", 2, 6);
        assert_eq!(object_record(&elf).unwrap(), b"RECORD");
        let other = elf_with("colibri_objects", b"..RECORD..", 2, 6);
        assert!(
            object_record(&other)
                .unwrap_err()
                .contains("no `colibri_object`")
        );
        let long = elf_with("colibri_object", b"..RECORD..", 2, 60);
        assert!(object_record(&long).is_err());
        assert!(object_record(b"not an elf file").is_err());
    }

    fn put_u64(elf: &mut [u8], at: usize, v: u64) {
        elf[at..at + 8].copy_from_slice(&v.to_le_bytes());
    }

    fn get_u64(elf: &[u8], at: usize) -> usize {
        u64::from_le_bytes(elf[at..at + 8].try_into().unwrap()) as usize
    }

    /// The file offset of section header `i` of a file made by `elf_with`.
    fn header_at(elf: &[u8], i: usize) -> usize {
        get_u64(elf, 0x28) + 64 * i
    }

    #[test]
    fn a_section_table_at_the_end_of_the_address_space_is_refused() {
        let mut elf = elf_with("colibri_object", b"..RECORD..", 2, 6);
        put_u64(&mut elf, 0x28, u64::MAX - 2);
        assert!(object_record(&elf).is_err());
        put_u64(&mut elf, 0x28, u64::MAX);
        assert!(object_record(&elf).is_err());
    }

    #[test]
    fn sections_with_huge_offsets_and_sizes_are_refused() {
        let good = elf_with("colibri_object", b"..RECORD..", 2, 6);
        // (section, field offset in its header): the data, the symbol table, the string table
        for (section, field) in [(1, 24), (1, 32), (2, 24), (2, 32), (3, 24), (3, 32)] {
            for v in [u64::MAX, u64::MAX - 1, u64::MAX - 7, 1 << 63] {
                let mut elf = good.clone();
                let at = header_at(&elf, section) + field;
                put_u64(&mut elf, at, v);
                let _ = object_record(&elf); // must not panic
                if ![(1, 32), (2, 32)].contains(&(section, field)) {
                    // (a data section claiming more bytes than the file has is harmless: the
                    // symbol's range is what is checked)
                    assert!(object_record(&elf).is_err(), "{section} {field} {v:#x}");
                }
            }
        }
    }

    #[test]
    fn a_symbol_value_near_the_end_of_the_address_space_is_refused() {
        let good = elf_with("colibri_object", b"..RECORD..", 2, 6);
        let sym_off = get_u64(&good, header_at(&good, 2) + 24);
        for (field, v) in [
            (8, u64::MAX),
            (8, u64::MAX - 3),
            (16, u64::MAX),
            (16, u64::MAX - 3),
        ] {
            let mut elf = good.clone();
            put_u64(&mut elf, sym_off + 24 + field, v);
            assert!(object_record(&elf).is_err(), "{field} {v:#x}");
        }
        // a value + length that wraps to a small number
        let mut elf = good.clone();
        put_u64(&mut elf, sym_off + 24 + 8, u64::MAX - 1);
        put_u64(&mut elf, sym_off + 24 + 16, 4);
        assert!(object_record(&elf).is_err());
    }

    #[test]
    fn single_byte_damage_to_an_object_never_panics() {
        let good = elf_with("colibri_object", b"..RECORD..", 2, 6);
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as usize
        };
        for _ in 0..4000 {
            let mut elf = good.clone();
            let at = next() % elf.len();
            elf[at] = next() as u8;
            let _ = object_record(&elf);
        }
        // every byte, with the extreme values
        for at in 0..good.len() {
            for v in [0u8, 0xff, 0x80, 0x7f] {
                let mut elf = good.clone();
                elf[at] = v;
                let _ = object_record(&elf);
            }
        }
    }
}
