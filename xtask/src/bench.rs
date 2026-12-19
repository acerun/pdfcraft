//! `cargo xtask bench`: build benchmark examples and run `tools/bench/run_bench.py`.
//!
//! ```text
//! cargo xtask bench [--phase <name>] [--rm-pdf <path>] [--dev] [--skip-ui] [--fixtures-only] [--verify]
//! ```

use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use anyhow::{Context, Result, bail};

use crate::gates;

const DEFAULT_PHASE: &str = "baseline";
const DEFAULT_RM_PDF: &str = r"C:\Users\run\OneDrive\Desktop\TProject\tmp\pdf_review\for_test\S32K3xxRM.pdf";
const RUNNER_SCRIPT: &str = "tools/bench/run_bench.py";
const ENGINE_PKG: &str = "pdfcraft-engine";
const ENGINE_EXAMPLE: &str = "review_bench";
const UI_PKG: &str = "pdfcraft-ui-egui";
const UI_EXAMPLE: &str = "ui_bench";
const USAGE: &str = "Usage: cargo xtask bench [--phase <name>] [--rm-pdf <path>] [--dev] [--skip-ui] [--fixtures-only] [--verify]";

#[derive(Debug, PartialEq, Eq)]
struct BenchArgs {
    phase: String,
    rm_pdf: PathBuf,
    dev: bool,
    skip_ui: bool,
    fixtures_only: bool,
    verify: bool,
}

impl Default for BenchArgs {
    fn default() -> Self {
        Self {
            phase: DEFAULT_PHASE.to_owned(),
            rm_pdf: PathBuf::from(DEFAULT_RM_PDF),
            dev: false,
            skip_ui: false,
            fixtures_only: false,
            verify: false,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ParseOutcome {
    Help,
    Run(BenchArgs),
}

pub fn run(args: &[String]) -> Result<()> {
    let opts = match parse_args(args)? {
        ParseOutcome::Help => {
            println!("{USAGE}");
            return Ok(());
        }
        ParseOutcome::Run(opts) => opts,
    };

    let root = gates::root();
    let (review_bench, ui_bench) = if opts.fixtures_only {
        (None, None)
    } else {
        let review = build_example(&root, ENGINE_PKG, ENGINE_EXAMPLE, opts.dev)?;
        let ui = if opts.skip_ui { None } else { Some(build_example(&root, UI_PKG, UI_EXAMPLE, opts.dev)?) };
        (Some(review), ui)
    };

    let py_args = runner_args(&opts, review_bench.as_deref(), ui_bench.as_deref());
    run_python(&root, &py_args)
}

fn parse_args(args: &[String]) -> Result<ParseOutcome> {
    let mut opts = BenchArgs::default();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if let Some(val) = arg.strip_prefix("--phase=") {
            opts.phase = non_empty_value("--phase", val)?.to_owned();
            continue;
        }
        if let Some(val) = arg.strip_prefix("--rm-pdf=") {
            opts.rm_pdf = PathBuf::from(non_empty_value("--rm-pdf", val)?);
            continue;
        }
        match arg.as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "--phase" => opts.phase = take_flag_value("--phase", &mut it)?.to_owned(),
            "--rm-pdf" => opts.rm_pdf = PathBuf::from(take_flag_value("--rm-pdf", &mut it)?),
            "--dev" => opts.dev = true,
            "--skip-ui" => opts.skip_ui = true,
            "--fixtures-only" => opts.fixtures_only = true,
            "--verify" => opts.verify = true,
            other => bail!("unexpected argument `{other}`\n{USAGE}"),
        }
    }
    Ok(ParseOutcome::Run(opts))
}

fn take_flag_value<'a>(flag: &str, iter: &mut std::slice::Iter<'a, String>) -> Result<&'a str> {
    let val = iter.next().map(String::as_str).with_context(|| format!("{flag} requires a value\n{USAGE}"))?;
    non_empty_value(flag, val)
}

fn non_empty_value<'a>(flag: &str, val: &'a str) -> Result<&'a str> {
    if val.is_empty() {
        bail!("{flag} value must not be empty\n{USAGE}");
    }
    Ok(val)
}

fn cargo_bin() -> OsString {
    std::env::var_os("CARGO").filter(|v| !v.is_empty()).unwrap_or_else(|| OsString::from("cargo"))
}

fn example_binary_path(target_dir: &Path, dev: bool, example: &str) -> PathBuf {
    let profile_dir = if dev { "debug" } else { "release" };
    target_dir.join(profile_dir).join("examples").join(format!("{example}{}", std::env::consts::EXE_SUFFIX))
}

fn build_example(root: &Path, package: &str, example: &str, dev: bool) -> Result<PathBuf> {
    let mut cmd = Command::new(cargo_bin());
    cmd.current_dir(root).arg("build");
    if !dev {
        cmd.arg("--release");
    }
    cmd.args(["-p", package, "--example", example]);

    let profile_flag = if dev { "" } else { " --release" };
    let what = format!("cargo build{profile_flag} -p {package} --example {example}");
    eprintln!("$ {what}");
    let status = cmd.status().with_context(|| format!("{what}: failed to spawn"))?;
    if !status.success() {
        bail!("{what}: exited with {status}");
    }

    let exe = example_binary_path(&gates::target_dir(), dev, example);
    if !exe.is_file() {
        bail!("{what}: expected binary not found at {}", exe.display());
    }
    Ok(exe)
}

fn runner_args(opts: &BenchArgs, review_bench: Option<&Path>, ui_bench: Option<&Path>) -> Vec<OsString> {
    let mut args = vec![
        OsString::from(RUNNER_SCRIPT),
        OsString::from("--phase"),
        OsString::from(opts.phase.as_str()),
        OsString::from("--rm-pdf"),
        opts.rm_pdf.as_os_str().to_os_string(),
    ];
    if let Some(exe) = review_bench {
        args.push(OsString::from("--review-bench"));
        args.push(exe.as_os_str().to_os_string());
    }
    if let Some(exe) = ui_bench {
        args.push(OsString::from("--ui-bench"));
        args.push(exe.as_os_str().to_os_string());
    }
    if opts.skip_ui {
        args.push(OsString::from("--skip-ui"));
    }
    if opts.fixtures_only {
        args.push(OsString::from("--fixtures-only"));
    }
    if opts.verify {
        args.push(OsString::from("--verify"));
    }
    args
}

fn format_cmd_for_log(program: &str, args: &[OsString]) -> String {
    let mut out = String::from(program);
    for arg in args {
        out.push(' ');
        out.push_str(&arg.to_string_lossy());
    }
    out
}

fn spawn_python(root: &Path, args: &[OsString]) -> Result<(String, ExitStatus)> {
    let candidates = match std::env::var_os("PYTHON").filter(|v| !v.is_empty()) {
        Some(bin) => vec![bin],
        None => vec![OsString::from("python"), OsString::from("python3")],
    };

    let mut last_not_found: Option<(String, std::io::Error)> = None;
    for program in candidates {
        let name = program.to_string_lossy().into_owned();
        let what = format_cmd_for_log(&name, args);
        eprintln!("$ {what}");
        match Command::new(&program).args(args).current_dir(root).status() {
            Ok(status) => return Ok((what, status)),
            Err(err) if err.kind() == ErrorKind::NotFound => last_not_found = Some((what, err)),
            Err(err) => return Err(err).with_context(|| format!("{what}: failed to spawn")),
        }
    }

    match last_not_found {
        Some((what, err)) => Err(err).with_context(|| format!("{what}: failed to spawn (ensure Python is on PATH)")),
        None => bail!("no Python interpreter configured"),
    }
}

fn run_python(root: &Path, args: &[OsString]) -> Result<()> {
    let script = root.join(RUNNER_SCRIPT);
    if !script.is_file() {
        bail!("benchmark runner script not found: {}", script.display());
    }
    let (what, status) = spawn_python(root, args)?;
    if !status.success() {
        bail!("{what}: exited with {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use super::{BenchArgs, DEFAULT_PHASE, DEFAULT_RM_PDF, ParseOutcome, RUNNER_SCRIPT, example_binary_path, parse_args, runner_args};

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).to_owned()).collect()
    }

    fn os(values: &[&str]) -> Vec<OsString> {
        values.iter().copied().map(OsString::from).collect()
    }

    #[test]
    fn parses_defaults_and_flags() {
        assert_eq!(parse_args(&[]).expect("defaults"), ParseOutcome::Run(BenchArgs::default()));

        let raw = args(&["--phase", "phase2", "--rm-pdf=custom.pdf", "--dev", "--skip-ui", "--fixtures-only", "--verify"]);
        let parsed = parse_args(&raw).expect("flags");
        let expected = BenchArgs {
            phase: "phase2".to_owned(),
            rm_pdf: PathBuf::from("custom.pdf"),
            dev: true,
            skip_ui: true,
            fixtures_only: true,
            verify: true,
        };
        assert_eq!(parsed, ParseOutcome::Run(expected));
    }

    #[test]
    fn help_and_invalid_args() {
        assert_eq!(parse_args(&args(&["--help"])).expect("help"), ParseOutcome::Help);
        assert!(parse_args(&args(&["--phase"])).is_err());
        assert!(parse_args(&args(&["--phase="])).is_err());
        assert!(parse_args(&args(&["--rm-pdf"])).is_err());
        assert!(parse_args(&args(&["--unknown"])).is_err());
    }

    #[test]
    fn builds_runner_args_for_full_and_skipped_modes() {
        let full = runner_args(&BenchArgs::default(), Some(Path::new("bin/review_bench")), Some(Path::new("bin/ui_bench")));
        let want_full = os(&[
            RUNNER_SCRIPT,
            "--phase",
            DEFAULT_PHASE,
            "--rm-pdf",
            DEFAULT_RM_PDF,
            "--review-bench",
            "bin/review_bench",
            "--ui-bench",
            "bin/ui_bench",
        ]);
        assert_eq!(full, want_full);

        let skip_ui_opts = BenchArgs { skip_ui: true, verify: true, ..BenchArgs::default() };
        let skip_ui = runner_args(&skip_ui_opts, Some(Path::new("bin/review_bench")), None);
        let want_skip =
            os(&[RUNNER_SCRIPT, "--phase", DEFAULT_PHASE, "--rm-pdf", DEFAULT_RM_PDF, "--review-bench", "bin/review_bench", "--skip-ui", "--verify"]);
        assert_eq!(skip_ui, want_skip);

        let fixtures_opts = BenchArgs { fixtures_only: true, ..BenchArgs::default() };
        let fixtures = runner_args(&fixtures_opts, None, None);
        let want_fixtures = os(&[RUNNER_SCRIPT, "--phase", DEFAULT_PHASE, "--rm-pdf", DEFAULT_RM_PDF, "--fixtures-only"]);
        assert_eq!(fixtures, want_fixtures);
    }

    #[test]
    fn example_binary_path_matches_profile_directory() {
        let rel = example_binary_path(Path::new("target"), false, "review_bench");
        let dbg = example_binary_path(Path::new("target"), true, "review_bench");
        let expected_name = format!("review_bench{}", std::env::consts::EXE_SUFFIX);
        assert_eq!(rel, PathBuf::from("target").join("release").join("examples").join(&expected_name));
        assert_eq!(dbg, PathBuf::from("target").join("debug").join("examples").join(&expected_name));
    }
}
