//! `runtimemetadata.json` generation with `js/udf-metadata.mjs` on Node and TypeScript.
//!
//! The expected files under `tests/fixtures` were produced by the Rayfin CLI 1.36.2 generator on
//! the same sources; a stand-in plays the 2.x CLI that generates the metadata on the SDK 2 line,
//! and the SDK 2.0 and 2.1 fixture apps, when installed, check it against their own CLIs.
//! Tests skip (with a note) when Node or TypeScript is unavailable: TypeScript
//! comes from `RAYFIN_LOCAL_TYPESCRIPT_DIR` (a folder `typescript` resolves from) or from the
//! explorer app (`RAYFIN_LOCAL_EXPLORER`, else `fabric-apps/apps/explorer` beside this repository).

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use rl_functions::metadata::{self, GenerateInput, MetadataError, RuntimeMetadata, Worker};
use rl_node::{LineSink, NodeRuntime};
use rl_tokens::Audience;
use serde_json::{Value, json};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
}

fn explorer() -> Option<PathBuf> {
    let dir = std::env::var_os("RAYFIN_LOCAL_EXPLORER")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fabric-apps/apps/explorer")
        });
    dir.join("rayfin/functions/runtimemetadata.json")
        .is_file()
        .then_some(dir)
}

fn typescript_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("RAYFIN_LOCAL_TYPESCRIPT_DIR") {
        return Some(dir.into());
    }
    let functions = explorer()?.join("rayfin").join("functions");
    functions
        .join("node_modules/typescript/package.json")
        .is_file()
        .then_some(functions)
}

async fn node() -> Option<NodeRuntime> {
    match NodeRuntime::discover().await {
        Ok(node) => Some(node),
        Err(error) => {
            eprintln!("skipped: {error}");
            None
        }
    }
}

/// Node and a TypeScript to generate with, or `None` (test skipped).
async fn toolchain() -> Option<(NodeRuntime, PathBuf)> {
    let Some(typescript) = typescript_dir() else {
        eprintln!("skipped: no TypeScript (set RAYFIN_LOCAL_TYPESCRIPT_DIR)");
        return None;
    };
    Some((node().await?, typescript))
}

fn sink() -> LineSink {
    Arc::new(|label, _stream, line| eprintln!("[{label}] {line}"))
}

/// Copies a fixture folder with LF line endings, as a checkout has them.
fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            let text = fs::read_to_string(entry.path()).unwrap();
            fs::write(target, text.replace("\r\n", "\n")).unwrap();
        }
    }
}

/// The fixture functions package in `dir`, with the UDF package's declarations installed.
fn fixture_app(dir: &Path) -> PathBuf {
    let app = dir.join("functions");
    copy_dir(&fixtures().join("udf-app"), &app);
    copy_dir(
        &fixtures().join("udf-stub"),
        &app.join("node_modules/@microsoft/fabric-user-data-functions"),
    );
    app
}

fn expected(name: &str) -> String {
    fs::read_to_string(fixtures().join(name))
        .unwrap()
        .replace("\r\n", "\n")
}

fn json(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

fn input(app: &Path, typescript: &Path) -> GenerateInput {
    GenerateInput {
        functions_dir: app.to_owned(),
        resolve_paths: vec![typescript.to_owned()],
        output_path: None,
    }
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn set_worker_version(app: &Path, version: &str) {
    let manifest = app.join("node_modules/@microsoft/fabric-user-data-functions/package.json");
    let mut package = json(&fs::read_to_string(&manifest).unwrap());
    package["version"] = version.into();
    fs::write(manifest, package.to_string()).unwrap();
}

/// A Rayfin CLI `version` beside the functions, with what `generateFunctionsTypes` generates the
/// metadata with: its generator lists `fromCli`, and the claims provider when `rayfin.yml`
/// declares dynamic claims (here, when a `dynamic-claims` file is beside the functions).
fn stand_in_cli(app: &Path, version: &str) -> PathBuf {
    let cli = app.join("node_modules/@microsoft/rayfin-cli");
    let utils = cli.join("dist/utils");
    write(
        &cli.join("package.json"),
        &format!(
            r#"{{"name": "@microsoft/rayfin-cli", "version": "{version}", "type": "module"}}"#
        ),
    );
    write(
        &utils.join("functions-metadata-generator.js"),
        r#"
export async function generateFunctionsMetadataFiles(dir, options) {
  const functions = [
    { functionName: 'fromCli', delegateParameters: [], contextAudiences: [], capabilities: ['sql'] },
  ];
  if (options.includeAuthClaims) {
    functions.push({ functionName: 'rayfin_auth_claims', delegateParameters: [], contextAudiences: [], capabilities: [] });
  }
  options.onDiagnostic({ code: 'unverified-context-capability', severity: 'warning', message: 'm',
    filePath: 'src/function_app.ts', line: 3, column: 7, functionName: 'fromCli' });
  const runtimeMetadata = { schemaVersion: '3.0', functions };
  return { runtimeMetadata, runtimeMetadataJson: JSON.stringify(runtimeMetadata, null, 2) };
}
"#,
    );
    write(
        &utils.join("functions-ts-program.js"),
        "export const createFunctionsProgram = () => null;\n",
    );
    write(
        &utils.join("config-utils.js"),
        "import fs from 'node:fs';\nimport path from 'node:path';\n\
         export const loadRayfinConfig = (dir) => fs.existsSync(path.join(dir, 'dynamic-claims'))\n\
         \x20 ? { services: { auth: { dynamicClaims: { enabled: true } } } } : {};\n",
    );
    write(
        &utils.join("feature-flags.js"),
        "export const shouldIncludeAuthClaims = (config) =>\n\
         \x20 config.services?.auth?.dynamicClaims !== undefined;\n",
    );
    let typescript = cli.join("node_modules/typescript");
    write(
        &typescript.join("package.json"),
        r#"{"name": "typescript", "version": "5.9.9", "main": "index.js"}"#,
    );
    write(
        &typescript.join("index.js"),
        "module.exports = { version: '5.9.9' };\n",
    );
    cli
}

#[tokio::test]
async fn explorer_metadata_matches_the_cli() {
    let Some(explorer) = explorer() else {
        eprintln!("skipped: the explorer app is not checked out (set RAYFIN_LOCAL_EXPLORER)");
        return;
    };
    let Some(node) = node().await else {
        return;
    };
    let functions = explorer.join("rayfin").join("functions");
    // Generated in place, written only to a temporary file: the app is never modified.
    let scratch = tempfile::tempdir().unwrap();
    let output = scratch.path().join("runtimemetadata.json");
    let mut request = GenerateInput::new(&functions);
    request.output_path = Some(output.clone());
    let generated = metadata::generate(&node, &request, &scratch.path().join("cache"), sink())
        .await
        .unwrap();

    let golden = fs::read_to_string(functions.join("runtimemetadata.json")).unwrap();
    assert_eq!(
        json(&generated.json),
        json(&golden),
        "differs from explorer's CLI-generated runtimemetadata.json (or that file is stale: \
         run `rayfin dev` in explorer)"
    );
    assert_eq!(generated.json, golden.replace("\r\n", "\n").trim_end());
    assert_eq!(generated.written, Some(true));
    assert_eq!(fs::read_to_string(&output).unwrap(), generated.json);
    assert!(generated.type_checked);
    assert!(generated.diagnostics.is_empty());
    assert_eq!(
        generated.metadata.audiences("askAnalyst"),
        [Audience::Ado, Audience::AzureAi]
    );
    assert_eq!(
        generated.metadata.audiences("startModelRefresh"),
        [Audience::Fabric]
    );
}

#[tokio::test]
async fn fixture_metadata_matches_the_cli() {
    let Some((node, typescript)) = toolchain().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let app = fixture_app(dir.path());
    let generated = metadata::generate(
        &node,
        &input(&app, &typescript),
        &dir.path().join("cache"),
        sink(),
    )
    .await
    .unwrap();

    assert_eq!(generated.json, expected("udf-app.expected.json"));
    assert!(generated.type_checked);
    assert!(generated.diagnostics.is_empty());
    assert_eq!(
        generated.source_files,
        ["src/function_app.ts", "src/more/extra.ts", "src/udf.ts"]
    );
    assert_eq!(generated.written, None);
    assert!(!app.join("runtimemetadata.json").exists());

    let metadata = generated.metadata;
    assert_eq!(metadata.validate(Worker::V1), Ok(()));
    assert_eq!(
        metadata.function_names().collect::<Vec<_>>(),
        [
            "ping",
            "whoAmI",
            "addNote",
            "askAgent",
            "search",
            "filterItems",
            "backlog",
            "legacyContext",
            "lakeFile",
            "namespaced",
            "nothingDeclared",
            "destructured",
            "legacyStyle",
            "syncHandler",
            "arrowNoAsync",
        ]
    );
    assert_eq!(
        metadata.audiences("askAgent"),
        [Audience::Ado, Audience::AzureAi]
    );
    assert_eq!(metadata.audiences("backlog"), [Audience::Ado]);
    assert_eq!(
        metadata.audiences("legacyContext"),
        [Audience::Fabric, Audience::Storage]
    );
    assert_eq!(metadata.audiences("ping"), []);
    let ask = metadata.function("askAgent").unwrap();
    assert!(ask.delegate_parameters[1].is_context());
    assert!(!ask.delegate_parameters[0].is_context());
}

#[tokio::test]
async fn v2_metadata_recognizes_context_aliases_and_qualified_names() {
    let Some((node, typescript)) = toolchain().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let app = fixture_app(dir.path());
    let manifest = app.join("node_modules/@microsoft/fabric-user-data-functions/package.json");
    let mut package = json(&fs::read_to_string(&manifest).unwrap());
    package["version"] = "2.0.0".into();
    fs::write(manifest, package.to_string()).unwrap();
    fs::write(
        app.join("src/aliases.ts"),
        "import { AudienceType, type RayfinContext } \
         from '@microsoft/fabric-user-data-functions';\n\
         import { udf } from './udf.js';\n\
         type AppContext = RayfinContext<Record<string, never>, AudienceType.Fabric>;\n\
         udf.func('aliased', async (ctx: AppContext) => typeof ctx);\n",
    )
    .unwrap();
    let generated = metadata::generate(
        &node,
        &input(&app, &typescript),
        &dir.path().join("cache"),
        sink(),
    )
    .await
    .unwrap();
    generated.metadata.validate(Worker::V2).unwrap();
    for (name, audiences) in [
        ("aliased", vec![Audience::Fabric]),
        ("namespaced", vec![Audience::Sql]),
        ("backlog", vec![Audience::Ado]),
        ("legacyContext", vec![Audience::Fabric, Audience::Storage]),
    ] {
        let function = generated.metadata.function(name).unwrap();
        assert!(
            function
                .delegate_parameters
                .iter()
                .any(|parameter| parameter.is_context()),
            "{name}: {function:?}"
        );
        assert_eq!(function.audiences(), audiences, "{name}");
    }
}

#[tokio::test]
async fn upgrading_the_worker_refreshes_current_v1_metadata() {
    let Some((node, typescript)) = toolchain().await else {
        return;
    };
    for with_stamp in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let app = fixture_app(dir.path());
        let request = input(&app, &typescript);
        let original_cache = dir.path().join("cache");
        let legacy = metadata::ensure_fresh_with(&node, &request, &original_cache, sink())
            .await
            .unwrap();
        let manifest = app.join("node_modules/@microsoft/fabric-user-data-functions/package.json");
        let mut package = json(&fs::read_to_string(&manifest).unwrap());
        package["version"] = "2.0.0".into();
        fs::write(manifest, package.to_string()).unwrap();
        assert!(!metadata::is_stale(&app, &metadata::metadata_path(&app)));

        let cache = if with_stamp {
            original_cache
        } else {
            dir.path().join("without-stamp")
        };
        let upgraded = metadata::ensure_fresh_with(&node, &request, &cache, sink())
            .await
            .unwrap();
        assert_ne!(upgraded, legacy, "with_stamp={with_stamp}");
        assert!(
            upgraded
                .function("namespaced")
                .unwrap()
                .delegate_parameters
                .iter()
                .any(|parameter| parameter.is_context())
        );
        assert_eq!(upgraded.audiences("namespaced"), [Audience::Sql]);
    }
}

#[tokio::test]
async fn the_sdk_2_cli_generates_the_metadata_with_its_options() {
    let Some(node) = node().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let app = fixture_app(dir.path());
    set_worker_version(&app, "2.1.0");
    stand_in_cli(&app, "2.1.0");
    let cache = dir.path().join("cache");
    let request = GenerateInput::new(&app);
    let from_cli = |claims: bool| {
        let function = |name: &str, capabilities: &[&str]| {
            json!({"functionName": name, "delegateParameters": [], "contextAudiences": [],
                   "capabilities": capabilities})
        };
        let mut functions = vec![function("fromCli", &["sql"])];
        if claims {
            functions.push(function("rayfin_auth_claims", &[]));
        }
        json!({"schemaVersion": "3.0", "functions": functions})
    };

    let generated = metadata::generate(&node, &request, &cache, sink())
        .await
        .unwrap();
    assert_eq!(json(&generated.json), from_cli(false));
    let warned: Vec<_> = generated
        .diagnostics
        .iter()
        .map(|diagnostic| (diagnostic.function_name.as_str(), diagnostic.code.as_str()))
        .collect();
    assert_eq!(warned, [("fromCli", "unverified-context-capability")]);

    fs::write(app.join("dynamic-claims"), "").unwrap();
    let generated = metadata::generate(&node, &request, &cache, sink())
        .await
        .unwrap();
    assert_eq!(json(&generated.json), from_cli(true));
}

/// The fixture app `tests/fixtures/apps/<name>` when its packages are installed.
fn installed_app(name: &str) -> Option<PathBuf> {
    let app = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/apps")
        .join(name);
    let installed = [
        "@microsoft/rayfin-cli",
        "@microsoft/fabric-user-data-functions",
    ]
    .iter()
    .all(|package| {
        app.join("node_modules")
            .join(package)
            .join("package.json")
            .is_file()
    });
    if !installed {
        eprintln!(
            "skipped {name}: its packages are not installed (run `npm ci` in {})",
            app.display()
        );
    }
    installed.then_some(app)
}

#[tokio::test]
async fn sdk_2_apps_keep_the_metadata_their_cli_writes() {
    let Some(node) = node().await else {
        return;
    };
    for name in ["sdk-v2", "sdk-v2-1"] {
        let Some(app) = installed_app(name) else {
            continue;
        };
        // Written as `rayfin dev` writes it. The fixture ignores the file, and commits the types
        // the CLI writes with it.
        let functions = app.join("rayfin").join("functions");
        let generator =
            app.join("node_modules/@microsoft/rayfin-cli/dist/utils/functions-types-generator.js");
        let script = format!(
            "const {{ pathToFileURL }} = await import('node:url');\n\
             const {{ generateFunctionsTypes }} = await import(pathToFileURL({}).href);\n\
             await generateFunctionsTypes({});\n",
            json!(generator),
            json!(functions)
        );
        let output = std::process::Command::new("node")
            .args(["--input-type=module", "--eval", &script])
            .current_dir(&functions)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let path = metadata::metadata_path(&functions);
        let written = fs::read_to_string(&path).unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();

        // No stamp vouches for a file the CLI wrote, so rayfin-local generates it again.
        let cache = tempfile::tempdir().unwrap();
        let fresh = metadata::ensure_fresh(&node, &functions, cache.path(), sink())
            .await
            .unwrap();
        assert_eq!(fresh.schema_version, "3.0", "{name}");
        assert_eq!(fs::read_to_string(&path).unwrap(), written, "{name}");
        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            modified,
            "{name}: rewritten"
        );
    }
}

#[tokio::test]
async fn off_the_sdk_2_line_rayfin_local_generates_the_metadata() {
    let Some((node, typescript)) = toolchain().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let app = fixture_app(dir.path());
    let cli = stand_in_cli(&app, "2.1.0");
    let cache = dir.path().join("cache");
    let request = input(&app, &typescript);

    // The 1.36 worker reads only what its own CLI writes.
    let generated = metadata::generate(&node, &request, &cache, sink())
        .await
        .unwrap();
    assert_eq!(generated.json, expected("udf-app.expected.json"));

    set_worker_version(&app, "2.1.0");
    stand_in_cli(&app, "1.36.2");
    let own = metadata::generate(&node, &request, &cache, sink())
        .await
        .unwrap();
    assert_eq!(own.metadata.schema_version, "2.0");
    // A 2.x CLI without one of the functions its `generateFunctionsTypes` uses.
    stand_in_cli(&app, "2.1.0");
    fs::remove_file(cli.join("dist/utils/feature-flags.js")).unwrap();
    let fallback = metadata::generate(&node, &request, &cache, sink())
        .await
        .unwrap();
    assert_eq!(fallback.json, own.json);
}

#[tokio::test]
async fn without_tsconfig_audiences_come_from_the_annotation_text() {
    let Some((node, typescript)) = toolchain().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let app = fixture_app(dir.path());
    fs::remove_file(app.join("tsconfig.json")).unwrap();
    let generated = metadata::generate(
        &node,
        &input(&app, &typescript),
        &dir.path().join("cache"),
        sink(),
    )
    .await
    .unwrap();

    assert_eq!(
        generated.json,
        expected("udf-app.no-tsconfig.expected.json")
    );
    assert!(!generated.type_checked);
    let warned: Vec<_> = generated
        .diagnostics
        .iter()
        .map(|diagnostic| (diagnostic.function_name.as_str(), diagnostic.code.as_str()))
        .collect();
    assert_eq!(
        warned,
        [
            "addNote",
            "askAgent",
            "backlog",
            "legacyContext",
            "namespaced",
            "legacyStyle"
        ]
        .map(|name| (name, "unverified-context-audience"))
    );
    // An alias cannot be resolved without the checker; the runtime binds nothing for it.
    assert_eq!(generated.metadata.audiences("backlog"), []);
}

#[tokio::test]
async fn ensure_fresh_regenerates_only_when_stale() {
    let Some((node, typescript)) = toolchain().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let app = fixture_app(dir.path());
    let cache = dir.path().join("cache");
    let request = input(&app, &typescript);
    let path = metadata::metadata_path(&app);
    let tick = || std::thread::sleep(Duration::from_millis(50));

    let generated = metadata::ensure_fresh_with(&node, &request, &cache, sink())
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        expected("udf-app.expected.json")
    );
    assert!(!metadata::is_stale(&app, &path));

    // A current file is used as it is.
    let mut edited: RuntimeMetadata = generated.clone();
    edited.functions.truncate(1);
    tick();
    fs::write(&path, serde_json::to_string_pretty(&edited).unwrap()).unwrap();
    let current = metadata::ensure_fresh_with(&node, &request, &cache, sink())
        .await
        .unwrap();
    assert_eq!(current, edited);

    // A newer source makes it regenerate.
    tick();
    let source = app.join("src").join("udf.ts");
    let touch = || fs::write(&source, fs::read_to_string(&source).unwrap()).unwrap();
    touch();
    assert!(metadata::is_stale(&app, &path));
    let regenerated = metadata::ensure_fresh_with(&node, &request, &cache, sink())
        .await
        .unwrap();
    assert_eq!(regenerated, generated);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        expected("udf-app.expected.json")
    );

    // A file the runtime would reject is regenerated even when it is newer.
    tick();
    fs::write(&path, r#"{"schemaVersion": "1.0", "functions": []}"#).unwrap();
    let repaired = metadata::ensure_fresh_with(&node, &request, &cache, sink())
        .await
        .unwrap();
    assert_eq!(repaired, generated);

    // Same content: the file is left alone, and the stamp in the cache vouches for it until an
    // input changes.
    tick();
    touch();
    let modified = || fs::metadata(&path).unwrap().modified().unwrap();
    let before = modified();
    metadata::ensure_fresh_with(&node, &request, &cache, sink())
        .await
        .unwrap();
    assert_eq!(modified(), before);
    assert!(metadata::is_stale(&app, &path));
    // Without the UDF declarations generating again would change `backlog` (its audience alias
    // no longer resolves), so equal metadata shows that nothing was generated.
    fs::remove_dir_all(app.join("node_modules")).unwrap();
    let vouched = metadata::ensure_fresh_with(&node, &request, &cache, sink())
        .await
        .unwrap();
    assert_eq!(vouched, generated);
    tick();
    touch();
    let unresolved = metadata::ensure_fresh_with(&node, &request, &cache, sink())
        .await
        .unwrap();
    assert_eq!(unresolved.audiences("backlog"), []);
    assert_ne!(
        fs::read_to_string(&path).unwrap(),
        expected("udf-app.expected.json")
    );
}

#[tokio::test]
async fn ensure_fresh_regenerates_after_a_source_saved_during_generation() {
    let Some((node, typescript)) = toolchain().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let app = fixture_app(dir.path());
    let cache = dir.path().join("cache");
    let request = input(&app, &typescript);
    let path = metadata::metadata_path(&app);
    let generated = metadata::ensure_fresh_with(&node, &request, &cache, sink())
        .await
        .unwrap();

    // The stamp holds the newest input before generation; a source saved while the helper ran is
    // newer than that, yet older than the file written when it finished.
    let set_modified = |file: &Path, time| {
        let file = fs::File::options().write(true).open(file).unwrap();
        file.set_modified(time).unwrap();
    };
    let saved = fs::metadata(&path).unwrap().modified().unwrap() + Duration::from_secs(1);
    set_modified(&app.join("src").join("udf.ts"), saved);
    set_modified(&path, saved + Duration::from_secs(1));
    assert!(!metadata::is_stale(&app, &path));
    // Without the UDF declarations generating again changes `backlog` (its audience alias no
    // longer resolves), which shows that the file was generated again.
    fs::remove_dir_all(app.join("node_modules")).unwrap();
    let regenerated = metadata::ensure_fresh_with(&node, &request, &cache, sink())
        .await
        .unwrap();
    assert_ne!(generated.audiences("backlog"), []);
    assert_eq!(regenerated.audiences("backlog"), []);
}

#[tokio::test]
async fn generation_errors_say_what_to_fix() {
    let Some((node, typescript)) = toolchain().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let app = fixture_app(dir.path());
    let cache = dir.path().join("cache");

    fs::remove_dir_all(app.join("src").join("more")).unwrap();
    fs::write(app.join("src").join("function_app.ts"), "export {};\n").unwrap();
    let error = metadata::ensure_fresh_with(&node, &input(&app, &typescript), &cache, sink())
        .await
        .unwrap_err();
    assert!(matches!(error, MetadataError::Generate { .. }), "{error}");
    assert!(
        error.to_string().contains("No udf.func() registrations"),
        "{error}"
    );
    assert!(!metadata::metadata_path(&app).exists());

    fs::remove_dir_all(app.join("src")).unwrap();
    let error = metadata::ensure_fresh_with(&node, &input(&app, &typescript), &cache, sink())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("source directory not found"),
        "{error}"
    );
}
