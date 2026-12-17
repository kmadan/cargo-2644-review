use std::fs;
use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use cargo_test_support::{
    Project, ProjectBuilder, basic_manifest, project, sleep_ms, slow_cpu_multiplier,
};
use serde_json::Value;

use crate::prelude::*;

const DEPENDENCY: &str = r#"
    const _: () = assert!(
        option_env!("CARGO_PRIMARY_PACKAGE").is_none(),
        "dependency was compiled as a primary package",
    );
    pub fn value() -> &'static str { "original" }
"#;
const CHANGED_DEPENDENCY: &str = "pub fn value() -> &'static str { \"changed\" }";

fn with_dependency() -> ProjectBuilder {
    project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                direct.path = "direct"

                [features]
                alternate = ["direct/alternate"]
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", direct::value()); }"#,
        )
        .file(
            "direct/Cargo.toml",
            r#"
                [package]
                name = "direct"
                version = "0.1.0"
                edition = "2024"

                [features]
                alternate = []
            "#,
        )
        .file("direct/src/lib.rs", DEPENDENCY)
}

fn build_command(p: &Project, prepare: bool, args: &[&str]) -> Command {
    let mut cargo = p.cargo("build --message-format=json");
    // Preparing and using an artifact must use the same Cargo channel.
    cargo.masquerade_as_nightly_cargo(&["dependencies-only"]);
    if prepare {
        cargo.args(&["--dependencies-only", "-Zunstable-options"]);
    }
    cargo.args(args).build_command()
}

#[track_caller]
fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "Cargo failed: {}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
}

fn build(p: &Project, prepare: bool, args: &[&str]) -> Output {
    let output = build_command(p, prepare, args).output().unwrap();
    assert_success(&output);
    output
}

fn artifact(output: &Output, target: &str) -> Option<Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|message| {
            message["reason"] == "compiler-artifact" && message["target"]["name"] == target
        })
}

fn artifact_fresh(output: &Output, target: &str) -> Option<bool> {
    artifact(output, target).map(|message| message["fresh"].as_bool().unwrap())
}

fn direct_library(output: &Output) -> PathBuf {
    let artifact = artifact(output, "direct").unwrap();
    artifact["filenames"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .map(PathBuf::from)
        .find(|path| path.extension().is_some_and(|suffix| suffix == "rlib"))
        .expect("the dependency produced a compiled library")
}

fn binary_output(p: &Project) -> String {
    let output = Command::new(p.bin("app")).output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[cargo_test]
fn prepares_transitive_dependencies_and_skips_roots() {
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nresolver = '3'\nmembers = ['app', 'other']",
        )
        .file(
            "app/Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"
                [dependencies]
                direct.path = "../direct"
                [build-dependencies]
                build_dep.path = "../build_dep"
            "#,
        )
        .file(
            "app/src/main.rs",
            "compile_error!(\"selected app compiled\");",
        )
        .file(
            "app/build.rs",
            "compile_error!(\"selected build script compiled\");",
        )
        .file("other/Cargo.toml", &basic_manifest("other", "0.1.0"))
        .file(
            "other/src/lib.rs",
            "compile_error!(\"selected library compiled\");",
        )
        .file(
            "direct/Cargo.toml",
            r#"
                [package]
                name = "direct"
                version = "0.1.0"
                edition = "2024"
                [dependencies]
                leaf.path = "../leaf"
            "#,
        )
        .file("direct/src/lib.rs", "pub use leaf::value;")
        .file("leaf/Cargo.toml", &basic_manifest("leaf", "0.1.0"))
        .file("leaf/src/lib.rs", DEPENDENCY)
        .file(
            "build_dep/Cargo.toml",
            &basic_manifest("build_dep", "0.1.0"),
        )
        .file("build_dep/src/lib.rs", "")
        .build();

    let output = build(&p, true, &["-p", "app", "-p", "other"]);
    for dependency in ["direct", "leaf", "build_dep"] {
        assert_eq!(
            artifact_fresh(&output, dependency),
            Some(false),
            "{dependency}"
        );
    }
    for root in ["app", "other", "build-script-build"] {
        assert_eq!(artifact_fresh(&output, root), None, "{root}");
    }

    let output = build_command(
        &p,
        true,
        &["-p", "app", "-p", "leaf", "--target-dir", "conflict"],
    )
    .output()
    .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("requires selected package `leaf`"),
        "{stderr}"
    );
    assert_eq!(artifact_fresh(&output, "direct"), None);
}

#[cargo_test]
fn reuses_prepared_artifacts() {
    let p = with_dependency().build();
    let preparation = build(&p, true, &[]);
    assert_eq!(artifact_fresh(&preparation, "direct"), Some(false));
    let compiled_library = direct_library(&preparation);
    let prepared = fs::read(&compiled_library).unwrap();
    let normal = build(&p, false, &[]);
    assert_eq!(artifact_fresh(&normal, "direct"), Some(true));
    assert_eq!(direct_library(&normal), compiled_library);
    assert_eq!(fs::read(compiled_library).unwrap(), prepared);
    assert_eq!(artifact_fresh(&normal, "app"), Some(false));
    assert_eq!(binary_output(&p), "original");
}

#[cargo_test]
fn rebuilds_after_feature_change() {
    let p = with_dependency()
        .file(
            "direct/src/lib.rs",
            r#"pub fn value() -> &'static str {
                if cfg!(feature = "alternate") { "alternate" } else { "original" }
            }"#,
        )
        .build();
    let preparation = build(&p, true, &[]);
    assert_eq!(artifact_fresh(&preparation, "direct"), Some(false));
    let normal = build(&p, false, &["--features", "alternate"]);
    assert_eq!(artifact_fresh(&normal, "direct"), Some(false));
    assert_eq!(binary_output(&p), "alternate");
}

#[cargo_test]
fn rebuilds_after_input_change() {
    let p = with_dependency().build();
    let preparation = build(&p, true, &[]);
    assert_eq!(artifact_fresh(&preparation, "direct"), Some(false));
    p.build_dir().move_into_the_past();
    p.change_file("direct/src/lib.rs", CHANGED_DEPENDENCY);
    let normal = build(&p, false, &[]);
    assert_eq!(artifact_fresh(&normal, "direct"), Some(false));
    assert_eq!(binary_output(&p), "changed");
}

#[cargo_test]
fn ordinary_build_compiles_root() {
    let p = with_dependency().build();
    let output = p
        .cargo("build --message-format=json")
        .build_command()
        .output()
        .unwrap();
    assert_success(&output);
    assert_eq!(artifact_fresh(&output, "direct"), Some(false));
    assert_eq!(artifact_fresh(&output, "app"), Some(false));
    assert_eq!(binary_output(&p), "original");
}

fn wait_for_compilation(server: &TcpListener, cargo: &mut Child) -> Option<TcpStream> {
    server.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + slow_cpu_multiplier(30);
    loop {
        match server.accept() {
            Ok((stream, _)) => return Some(stream),
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(error) => panic!("could not wait for macro expansion: {error}"),
        }
        if cargo.try_wait().unwrap().is_some() {
            return None;
        }
        if Instant::now() >= deadline {
            cargo.kill().unwrap();
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cargo_test]
fn rebuilds_after_input_changes_during_preparation() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let direct = |body| format!("gate::wait!();\n{body}");
    let p = with_dependency()
        .file(
            "direct/Cargo.toml",
            r#"
                [package]
                name = "direct"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                gate.path = "../gate"

                [features]
                alternate = []
            "#,
        )
        .file("direct/src/lib.rs", &direct(DEPENDENCY))
        .file(
            "gate/Cargo.toml",
            "[package]\nname = 'gate'\nversion = '0.1.0'\nedition = '2024'\n[lib]\nproc-macro = true",
        )
        .file(
            "gate/src/lib.rs",
            r#"
                use proc_macro::TokenStream;
                use std::io::Read;
                use std::net::TcpStream;

                #[proc_macro]
                pub fn wait(_: TokenStream) -> TokenStream {
                    if let Ok(addr) = std::env::var("TEST_DEPENDENCY_COMPILING") {
                        let mut stream = TcpStream::connect(addr).unwrap();
                        stream.read_to_end(&mut Vec::new()).unwrap();
                    }
                    TokenStream::new()
                }
            "#,
        )
        .build();
    let mut cargo = build_command(&p, true, &[])
        .env(
            "TEST_DEPENDENCY_COMPILING",
            server.local_addr().unwrap().to_string(),
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stream = wait_for_compilation(&server, &mut cargo);
    if stream.is_some() {
        sleep_ms(1000);
        p.change_file("direct/src/lib.rs", &direct(CHANGED_DEPENDENCY));
    }
    let compiled = stream.is_some();
    drop(stream);
    let preparation = cargo.wait_with_output().unwrap();
    assert_success(&preparation);
    assert!(compiled, "the dependency's macro did not run");
    assert_eq!(artifact_fresh(&preparation, "direct"), Some(false));

    let normal = build(&p, false, &[]);
    assert_eq!(artifact_fresh(&normal, "direct"), Some(false));
    assert_eq!(binary_output(&p), "changed");
}

#[cargo_test]
fn stable_rejects_dependencies_only() {
    let p = with_dependency().build();
    let output = p
        .cargo("build --dependencies-only")
        .build_command()
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(101));
    assert!(
        stderr.contains("`--dependencies-only` flag is unstable"),
        "{stderr}"
    );
    assert!(stderr.contains("nightly channel of Cargo"), "{stderr}");
    assert!(!p.build_dir().exists());
}

#[cargo_test]
fn reports_dependency_failure() {
    let p = with_dependency()
        .file(
            "direct/src/lib.rs",
            "compile_error!(\"dependency build failed\");",
        )
        .build();
    let output = build_command(&p, true, &[]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(101));
    assert!(stderr.contains("could not compile `direct`"), "{stderr}");
    assert!(stdout.contains("dependency build failed"), "{stdout}");
    assert_eq!(artifact_fresh(&output, "app"), None);
}

#[cargo_test]
fn dependency_free_workspace_skips_root() {
    let p = project()
        .file(
            "src/main.rs",
            "compile_error!(\"dependency-free root compiled\");",
        )
        .file(
            "src/lib.rs",
            "compile_error!(\"dependency-free library compiled\");",
        )
        .file(
            "build.rs",
            "compile_error!(\"dependency-free build script compiled\");",
        )
        .build();
    let output = build(&p, true, &[]);
    assert_eq!(artifact_fresh(&output, "foo"), None);
    assert_eq!(artifact_fresh(&output, "build-script-build"), None);
}

#[cargo_test]
fn concurrent_builds_reuse_prepared_artifacts() {
    let p = with_dependency().build();
    let preparation = build(&p, true, &[]);
    assert_eq!(artifact_fresh(&preparation, "direct"), Some(false));
    let compiled_library = direct_library(&preparation);
    let prepared_at = fs::metadata(&compiled_library).unwrap().modified().unwrap();
    let builds: Vec<_> = (0..3)
        .map(|_| {
            build_command(&p, false, &[])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let mut root_compilations = 0;
    for cargo in builds {
        let output = cargo.wait_with_output().unwrap();
        assert_success(&output);
        assert_eq!(artifact_fresh(&output, "direct"), Some(true));
        assert_eq!(direct_library(&output), compiled_library);
        if !artifact_fresh(&output, "app").unwrap() {
            root_compilations += 1;
        }
    }
    assert_eq!(root_compilations, 1);
    assert_eq!(
        fs::metadata(compiled_library).unwrap().modified().unwrap(),
        prepared_at
    );
    assert_eq!(binary_output(&p), "original");
}
