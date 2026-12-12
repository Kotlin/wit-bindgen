use crate::{Compile, LanguageMethods, Runner, Verify};
use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use std::process::{Command, ExitStatus};
use std::sync::{Mutex, OnceLock};
use std::{env, fs};

// auto pull kotlin compiler binary to test compilation

pub const KOTLIN_VERSION: &str = "2.5.0";
// pub const KOTLIN_ZIP_SHA: &str = "5c3699980e09a65328d56a16aa8896ba0a421ce97865ca287c623897bf20a98e";

fn simple_cmd_wrapper(dir: &PathBuf, full_cmd: &str) -> ExitStatus {
    let mut it = full_cmd.split_whitespace();
    let mut cmd = Command::new(it.next().unwrap());
    let cmd = cmd.current_dir(dir).args(it);

    cmd.status().expect("Failed to execute process")
}

static COMPILED_MODULE_NUM: Mutex<Option<PathBuf>> = Mutex::new(None);

#[derive(Debug)]
struct KotlincWasm {
    pub path_to_tmpdir: PathBuf,
    pub path_to_dist: PathBuf,
}

impl KotlincWasm {
    const MODULE_BASE_NAME: &str = "main";

    const DISABLED_WARNINGS: &[&str] = &[
        "REDUNDANT_ELSE_IN_WHEN",
        "UNCHECKED_CAST",
        // we assert this on options, but not all options are represented using nullable types
        "UNNECESSARY_NOT_NULL_ASSERTION",
    ];

    fn compile(&self, unique_test_str: &str, files: &[PathBuf]) -> Result<()> {
        self.compile_to_wasm(unique_test_str, files).map(|_| ())
    }

    /// Compiles `files` and returns the path of the resulting core module.
    fn compile_to_wasm(&self, unique_test_str: &str, files: &[PathBuf]) -> Result<PathBuf> {
        let module_name = format!("{}-{}", Self::MODULE_BASE_NAME, unique_test_str);
        let path_to_kotlinc = self
            .path_to_dist
            .join("bin/kotlinc-wasm")
            .to_str()
            .unwrap()
            .to_string();
        let path_to_outdir = self
            .path_to_tmpdir
            .join(format!("out{}", unique_test_str))
            .to_str()
            .unwrap()
            .to_string();
        let path_to_stdlib = self
            .path_to_dist
            .join("lib/kotlin-stdlib-wasm-wasi.klib")
            .to_str()
            .unwrap()
            .to_string();

        let files_as_str = files
            .iter()
            .map(|p| p.to_str().unwrap())
            .collect::<Vec<_>>()
            .join(" ");

        let flags_for_disabled_warnings = Self::DISABLED_WARNINGS
            .iter()
            .map(|&flag| format!("-Xwarning-level={flag}:disabled"))
            .collect::<Vec<_>>()
            .join(" ");

        // stage 1: to klib
        if !simple_cmd_wrapper(
            &self.path_to_tmpdir,
            format!(
                "{path_to_kotlinc} \
            -Xwasm-target=wasm-wasi \
            -Xrender-internal-diagnostic-names \
            {flags_for_disabled_warnings} \
            -ir-output-dir {path_to_outdir} \
            -ir-output-name {module_name} \
            -libraries {path_to_stdlib} \
            {}
            ",
                files_as_str.as_str()
            )
            .as_str(),
        )
        .success()
        {
            bail!("Stage 1 of compilation failed");
        }

        // stage 2: to binary
        if !simple_cmd_wrapper(
            &self.path_to_tmpdir,
            format!(
                "{path_to_kotlinc} \
            -Xwasm-target=wasm-wasi \
            -Xrender-internal-diagnostic-names \
            {flags_for_disabled_warnings} \
            -Xir-produce-js \
            -Xinclude={path_to_outdir}/{module_name}.klib \
            -ir-output-dir {path_to_outdir} \
            -ir-output-name {module_name} \
            -libraries {path_to_stdlib} \
            {}
            ",
                files_as_str.as_str()
            )
            .as_str(),
        )
        .success()
        {
            bail!("Stage 2 of compilation failed");
        }

        Ok(PathBuf::from(path_to_outdir).join(format!("{module_name}.wasm")))
    }
}
// intentionally not dropped right now, because we want to reuse it anyway
// impl Drop for KotlincWasm{
//     fn drop(&mut self) {
//         fs::remove_dir_all(&self.path_to_tmpdir).expect("Failed to remove temp dir")
//     }
// }

static KOTLINC_DOWNLOAD: OnceLock<KotlincWasm> = OnceLock::new();
fn reuse_or_download_kotlinc_wasm() -> Result<KotlincWasm> {
    let path_to_tmpdir = env::temp_dir().join(format!("kotlinc-wasm-v{KOTLIN_VERSION}"));

    if path_to_tmpdir.join("successful-download").exists() {
        // previous run on this machine has downloaded it already
        return Ok(KotlincWasm {
            path_to_tmpdir: path_to_tmpdir.clone(),
            path_to_dist: path_to_tmpdir.clone().join("kotlinc"),
        });
    }

    // doesn't exist yet, so create and download
    fs::create_dir_all(&path_to_tmpdir)?;

    return download_and_extract_kotlinc_wasm(path_to_tmpdir);
}

/// Bit makeshift right now, fix once we can actually access the wasm-wasi stdlib in the dist
fn download_and_extract_kotlinc_wasm(path_to_tmpdir: PathBuf) -> Result<KotlincWasm> {
    if !simple_cmd_wrapper(&path_to_tmpdir, format!("curl -L --fail --remove-on-error -O https://github.com/JetBrains/kotlin/releases/download/v{KOTLIN_VERSION}/kotlin-compiler-{KOTLIN_VERSION}.zip").as_str()).success() {
        bail!("Failed to download kotlin compiler release");
    }

    if !simple_cmd_wrapper(
        &path_to_tmpdir,
        format!("unzip kotlin-compiler-{KOTLIN_VERSION}.zip").as_str(),
    )
    .success()
    {
        bail!("Failed to extract kotlin compiler release");
    }

    simple_cmd_wrapper(&path_to_tmpdir, "touch successful-download");

    Ok(KotlincWasm {
        path_to_dist: path_to_tmpdir.join("kotlinc"),
        path_to_tmpdir,
    })
}

pub struct Kotlin;

impl LanguageMethods for Kotlin {
    fn display(&self) -> &str {
        "kotlin"
    }

    fn comment_prefix_for_test_config(&self) -> Option<&str> {
        Some("//@")
    }

    fn prepare(&self, runner: &mut Runner) -> Result<()> {
        KOTLINC_DOWNLOAD
            .set(reuse_or_download_kotlinc_wasm()?)
            .expect("KOTLINC_WASM was mistakenly initialized already");
        Ok(())
    }

    fn default_bindgen_args_for_codegen(&self) -> &[&str] {
        &["--generate-stubs"]
    }

    fn codegen_test_variants(&self) -> &[(&str, &[&str])] {
        &[(
            "visibility-internal",
            &["--declaration-visibility=internal"],
        )]
    }

    fn should_fail_verify(
        &self,
        _runner: &Runner,
        name: &str,
        _config: &crate::config::WitConfig,
        _args: &[String],
    ) -> bool {
        // Test variants shouldn't change anything about which tests we ignore
        let name = name.trim_end_matches("-visibility-internal");

        // TODO: these should also be fixed, but depend on unimplemented features, which is less critical
        if matches!(
            name,
            "map.wit" | "map-in-world.wit" | "map-named-wit-map.wit"
        ) {
            return true;
        }

        // TODO: fix these codegen failures
        if matches!(
            name,
            "resource-alias.wit"
                | "import-and-export-resource-alias.wit"
                | "resources-in-aggregates.wit"
                | "issue929-only-methods.wit"
                | "resource-local-alias.wit"
                | "resources-with-lists.wit"
                | "resource-fallible-constructor.wit"
                | "import-and-export-resource.wit"
                | "resources-with-futures.wit" // hits import-and-export-resource limitation
                | "resources-with-streams.wit" // hits import-and-export-resource limitation
                | "issue1515-special-in-comment.wit"
                | "issue929.wit"
                | "named-fixed-length-list.wit"
        ) {
            return true;
        }

        // TODO: fix these Kotlin compilation failures
        matches!(
            name,
            "multiversion" // TODO need to support multiple versions of the same package
                // misc:
                | "issue-1515-special-in-comment.wit" // comment "*/" injection
                | "issue1731.wit" // comment "*/" injection
                | "issue1642.wit" // importing the same interface under multiple names
        )
    }

    // TODO probably use runner, e.g. for run_command?

    fn verify(&self, runner: &Runner, verify: &Verify) -> Result<()> {
        let test_crate = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

        // KOTLINC_DOWNLOAD is initialized in prepare()
        let kotlinc_wasm = KOTLINC_DOWNLOAD.get().unwrap();

        // first get the files without a fixed name
        let mut files = verify
            .bindings_dir
            .read_dir()?
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                entry
                    .path()
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(String::from)
            })
            .filter(|name| name.ends_with(".kt"))
            .map(|name| verify.bindings_dir.join(name))
            .collect::<Vec<_>>();

        // then add component support (its not on the same flat level as the other files)
        files.push(
            files
                .first()
                .unwrap()
                .parent()
                .unwrap()
                .join("runtime")
                .join("ComponentSupport.kt")
                .to_path_buf(),
        );

        let filename = verify.wit_test.file_name().unwrap().to_str().unwrap();
        let args = verify.args;

        let unique_test_str = format!("{}_{}", filename, args.join("_"));

        kotlinc_wasm.compile(&*unique_test_str, &*files)
    }

    fn compile(&self, runner: &Runner, compile: &Compile<'_>) -> Result<()> {
        let kotlinc_wasm = KOTLINC_DOWNLOAD.get().unwrap();

        // The user's `runner.kt` / `test.kt` implements the generated interfaces
        // and lives in the same `bindings` package as the generated code.
        let user_src = compile.bindings_dir.join("UserImpl.kt");
        fs::write(&user_src, &compile.component.contents)?;

        let mut files = compile
            .bindings_dir
            .read_dir()?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "kt"))
            .collect::<Vec<_>>();
        files.push(
            compile
                .bindings_dir
                .join("runtime")
                .join("ComponentSupport.kt"),
        );

        let unique = compile
            .artifacts_dir
            .to_str()
            .context("non-utf8 artifacts path")?
            .replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        let core_wasm = kotlinc_wasm.compile_to_wasm(&unique, &files)?;

        runner
            .convert_core_module_to_component(&core_wasm, compile)
            .with_context(|| format!("failed to convert {core_wasm:?}"))
    }
}
