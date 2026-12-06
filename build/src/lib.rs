use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "../../macros/src/probe_hash.rs"]
mod probe_hash;
#[path = "../../macros/src/probe_marker.rs"]
mod probe_marker;
use probe_marker::NOT_COMPILED_MARKER;

const MACROS_CRATE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../macros");
const TOOLCHAIN_VARIABLE: &str = "TRACEKIT_PROBE_TOOLCHAIN";
const CARGO_VARIABLE: &str = "TRACEKIT_PROBE_CARGO";
const DEFAULT_TOOLCHAIN: &str = "nightly";
const SCANNED_DIRECTORIES: [&str; 4] = ["src", "tests", "examples", "benches"];
const INVOCATION: &str = "probes!";

fn rust_files(directory: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            found.push(path);
        }
    }
}

fn without_line_comments(source: &str) -> String {
    source
        .lines()
        .map(|line| line.split("//").next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

// ponytail: textual scan; a brace inside a string literal or a block comment inside a probe set confuses it
fn probe_sets(source: &str) -> Vec<String> {
    let source = without_line_comments(source);
    let mut sets = Vec::new();
    let mut rest = source.as_str();
    while let Some(at) = rest.find(INVOCATION) {
        rest = &rest[at + INVOCATION.len()..];
        let Some(body) = rest.trim_start().strip_prefix('{') else {
            continue;
        };
        let mut depth = 1usize;
        let end = body.char_indices().find_map(|(index, character)| {
            match character {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            (depth == 0).then_some(index)
        });
        if let Some(end) = end {
            sets.push(body[..end].to_string());
            rest = &body[end..];
        }
    }
    sets
}

fn write_probe_crate(directory: &Path, probes: &str) -> std::io::Result<()> {
    fs::create_dir_all(directory.join("src"))?;
    fs::create_dir_all(directory.join(".cargo"))?;
    fs::write(
        directory.join("Cargo.toml"),
        format!(
            r#"[package]
name = "tracekit-compiled-probes"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[dependencies]
aya-ebpf = "0.3.0"
tracekit-macros = {{ path = {MACROS_CRATE:?} }}

[profile.release]
opt-level = 3
panic = "abort"
codegen-units = 1
lto = true
debug = false
"#
        ),
    )?;
    fs::write(
        directory.join(".cargo/config.toml"),
        "[build]\ntarget = \"bpfel-unknown-none\"\n\n[unstable]\nbuild-std = [\"core\"]\n",
    )?;
    fs::write(
        directory.join("src/main.rs"),
        format!("#![no_std]\n#![no_main]\n\ntracekit_macros::probes_kernel! {{\n{probes}\n}}\n"),
    )
}

fn inherited_by_the_nested_build(variable: &str) -> bool {
    let set_by_the_outer_cargo = variable.starts_with("CARGO")
        || variable.starts_with("RUSTC")
        || matches!(
            variable,
            "RUSTFLAGS" | "RUSTDOC" | "RUSTUP_TOOLCHAIN" | "TARGET" | "HOST"
        );
    !set_by_the_outer_cargo || variable == "CARGO_HOME"
}

fn nested_cargo() -> Command {
    let inherited =
        std::env::vars().filter(|(variable, _)| inherited_by_the_nested_build(variable));
    let Some(nightly_cargo) = std::env::var_os(CARGO_VARIABLE).map(PathBuf::from) else {
        let toolchain =
            std::env::var(TOOLCHAIN_VARIABLE).unwrap_or_else(|_| DEFAULT_TOOLCHAIN.to_string());
        let mut cargo = Command::new("rustup");
        cargo
            .env_clear()
            .envs(inherited)
            .args(["run", &toolchain, "cargo"]);
        return cargo;
    };
    let mut path = vec![
        nightly_cargo
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default(),
    ];
    path.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let mut cargo = Command::new(&nightly_cargo);
    cargo.env_clear().envs(inherited).env(
        "PATH",
        std::env::join_paths(path).expect("PATH entries hold no separator"),
    );
    cargo
}

fn compile(crate_directory: &Path, target_directory: &Path) -> Result<PathBuf, String> {
    let mut cargo = nested_cargo();
    cargo
        .args(["build", "--release", "--target-dir"])
        .arg(target_directory)
        .current_dir(crate_directory);
    let output = cargo
        .output()
        .map_err(|e| format!("could not run {:?}: {e}", cargo.get_program()))?;
    if !output.status.success() {
        return Err(format!(
            "building for BPF failed (needs bpf-linker on PATH and a nightly toolchain with rust-src: a rustup toolchain named by {TOOLCHAIN_VARIABLE}, or its cargo binary named by {CARGO_VARIABLE}):\n{}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(target_directory.join("bpfel-unknown-none/release/tracekit-compiled-probes"))
}

pub fn compile_probes() {
    let manifest_directory =
        PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("run from a build script"));
    let out_directory =
        PathBuf::from(std::env::var_os("OUT_DIR").expect("run from a build script"));
    println!("cargo:rerun-if-env-changed={TOOLCHAIN_VARIABLE}");
    println!("cargo:rerun-if-env-changed={CARGO_VARIABLE}");
    let mut sources = Vec::new();
    for directory in SCANNED_DIRECTORIES {
        println!("cargo:rerun-if-changed={directory}");
        rust_files(&manifest_directory.join(directory), &mut sources);
    }
    for source in sources {
        let Ok(text) = fs::read_to_string(&source) else {
            continue;
        };
        for probes in probe_sets(&text) {
            let name = format!(
                "tracekit-probes-{:016x}",
                probe_hash::probe_set_hash(&probes)
            );
            let object = out_directory.join(format!("{name}.o"));
            let crate_directory = out_directory.join(&name);
            let compiled = write_probe_crate(&crate_directory, &probes)
                .map_err(|e| e.to_string())
                .and_then(|()| {
                    compile(
                        &crate_directory,
                        &out_directory.join("tracekit-probes-target"),
                    )
                })
                .and_then(|built| fs::copy(built, &object).map_err(|e| e.to_string()));
            if let Err(reason) = compiled {
                println!(
                    "cargo:warning=tracekit probes in {} were not compiled; they will report Unsupported at run time. {}",
                    source.display(),
                    reason.lines().next().unwrap_or_default()
                );
                fs::write(&object, format!("{NOT_COMPILED_MARKER}{reason}"))
                    .expect("OUT_DIR is writable");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_sets_are_found_with_nested_braces_and_without_comments() {
        let source = "fn f() { let p = tracekit::probes! {\n tracepoint a:b { @n = count(); } // note {\n }; }\nprobes!(not_this);";
        let sets = probe_sets(source);
        assert_eq!(sets.len(), 1);
        assert_eq!(
            probe_hash::probe_set_hash(&sets[0]),
            probe_hash::probe_set_hash("tracepoint a : b { @ n = count ( ) ; }")
        );
    }
}
