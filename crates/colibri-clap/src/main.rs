//! `colibri-clap`: builds a CLAP plugin written in Colibri.
//!
//! ```text
//! colibri-clap build [DIR] -o out.clap [--colibri PATH] [-- <args of colibri build-rt>]
//! ```
//!
//! The build is the one of the real-time design (9.4): `colibri build-rt` compiles the
//! `@realtime` code of the package to an object and writes the pack that goes with it; a
//! generated cdylib links that object and exports the CLAP entry of `colibri-clap-host`; and
//! `colibri build --lib --runner` appends the program to the cdylib, which is the `.clap`.
//! Before the program is appended, the build checks what it promises: the object has no
//! undefined symbol, the library exports only `clap_entry`, and panics unwind (the shims catch
//! them).

mod cargo_project;
mod gates;
mod steps;

use std::path::PathBuf;
use std::process::ExitCode;

/// The options of `colibri-clap build`.
#[derive(Debug, PartialEq, Eq)]
pub struct BuildOptions {
    /// The package folder.
    pub dir: PathBuf,
    /// The `.clap` file to write.
    pub out: PathBuf,
    /// The `colibri` to run (with the `aot` feature).
    pub colibri: PathBuf,
    /// Where the intermediate files go (and, by default, the cargo target of the generated cdylib).
    pub work: Option<PathBuf>,
    /// The cargo target folder of the generated cdylib: share one between builds to build the
    /// dependencies once.
    pub target_dir: Option<PathBuf>,
    /// The folder of the `colibri-clap-host` crate to build against.
    pub host_crate: Option<PathBuf>,
    /// Extra arguments for `colibri build-rt`.
    pub rt_args: Vec<String>,
    /// For tests (not in the usage text): build the library with the host crate's `alloc-audit`
    /// feature, a counting allocator on the audio thread, and the object for it (`--rt-audit`).
    pub alloc_audit: bool,
}

const USAGE: &str = "\
colibri-clap: builds CLAP plugins written in Colibri

usage:
  colibri-clap build [DIR] -o OUT.clap [options] [-- ARGS FOR colibri build-rt]

options:
  -o, --output FILE     the plugin file to write (default: NAME.clap in the current folder)
  --colibri PATH        the `colibri` to use, built with `--features aot`
                        (default: $COLIBRI, then `colibri` on the PATH)
  --work DIR            where intermediate files and the cargo target go
                        (default: DIR/target/colibri-clap)
  --target-dir DIR      the cargo target folder of the generated library
                        (default: WORK/target; or $COLIBRI_CLAP_TARGET_DIR)
  --host-crate DIR      the colibri-clap-host crate to build against
                        (default: the one next to this tool's sources)
  -h, --help            this text
";

/// Reads the arguments after `build`.
pub fn parse_build(args: &[String], env_colibri: Option<String>) -> Result<BuildOptions, String> {
    let mut dir = None;
    let mut out = None;
    let mut colibri = None;
    let mut work = None;
    let mut target_dir = None;
    let mut host_crate = None;
    let mut rt_args = Vec::new();
    let mut alloc_audit = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = |what: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{what} needs a value"))
        };
        match a.as_str() {
            "-o" | "--output" => out = Some(PathBuf::from(value("--output")?)),
            "--colibri" => colibri = Some(PathBuf::from(value("--colibri")?)),
            "--work" => work = Some(PathBuf::from(value("--work")?)),
            "--target-dir" => target_dir = Some(PathBuf::from(value("--target-dir")?)),
            "--host-crate" => host_crate = Some(PathBuf::from(value("--host-crate")?)),
            "--alloc-audit" => alloc_audit = true,
            "--" => {
                rt_args.extend(it.by_ref().cloned());
                break;
            }
            s if s.starts_with('-') => return Err(format!("unknown option `{s}`")),
            s => {
                if dir.replace(PathBuf::from(s)).is_some() {
                    return Err("only one package folder can be given".to_string());
                }
            }
        }
    }
    let dir = dir.unwrap_or_else(|| PathBuf::from("."));
    let out = match out {
        Some(o) => o,
        None => {
            let stem = steps::package_stem(&dir)?;
            PathBuf::from(format!("{stem}.clap"))
        }
    };
    let colibri = colibri
        .or_else(|| env_colibri.filter(|s| !s.is_empty()).map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("colibri"));
    Ok(BuildOptions {
        dir,
        out,
        colibri,
        work,
        target_dir,
        host_crate,
        rt_args,
        alloc_audit,
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("build") => {
            let opts = match parse_build(&args[1..], std::env::var("COLIBRI").ok()) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("colibri-clap: {e}\n\n{USAGE}");
                    return ExitCode::from(2);
                }
            };
            match steps::build(&opts) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("colibri-clap: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("-h" | "--help" | "help") | None => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("colibri-clap: unknown command `{other}`\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn build_options_are_read() {
        let o = parse_build(
            &args(&[
                "examples/gain",
                "-o",
                "out/gain.clap",
                "--colibri",
                "/x/colibri",
            ]),
            None,
        )
        .unwrap();
        assert_eq!(o.dir, PathBuf::from("examples/gain"));
        assert_eq!(o.out, PathBuf::from("out/gain.clap"));
        assert_eq!(o.colibri, PathBuf::from("/x/colibri"));
        assert!(o.rt_args.is_empty());
        assert!(!o.alloc_audit);
        let o = parse_build(&args(&[".", "-o", "a.clap", "--alloc-audit"]), None).unwrap();
        assert!(o.alloc_audit);
    }

    #[test]
    fn the_environment_names_colibri_when_no_option_does() {
        let o = parse_build(&args(&[".", "-o", "a.clap"]), Some("/e/colibri".into())).unwrap();
        assert_eq!(o.colibri, PathBuf::from("/e/colibri"));
        let o = parse_build(&args(&[".", "-o", "a.clap"]), None).unwrap();
        assert_eq!(o.colibri, PathBuf::from("colibri"));
        let o = parse_build(
            &args(&[".", "-o", "a.clap", "--colibri", "/o/colibri"]),
            Some("/e/colibri".into()),
        )
        .unwrap();
        assert_eq!(o.colibri, PathBuf::from("/o/colibri"));
    }

    #[test]
    fn what_follows_the_double_dash_is_for_build_rt() {
        let o = parse_build(
            &args(&[".", "-o", "a.clap", "--", "--budget-safety", "8", "-o"]),
            None,
        )
        .unwrap();
        assert_eq!(o.rt_args, args(&["--budget-safety", "8", "-o"]));
    }

    #[test]
    fn bad_options_are_errors() {
        assert!(parse_build(&args(&["--nope"]), None).is_err());
        assert!(parse_build(&args(&["a", "b", "-o", "x"]), None).is_err());
        assert!(parse_build(&args(&[".", "-o"]), None).is_err());
    }
}
