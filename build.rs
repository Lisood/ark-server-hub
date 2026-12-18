use std::{env, fs, path::Path};

/// Output of a git command, or None where git or the repository isn't there.
fn git(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git").args(args).output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|text| out.status.success() && !text.is_empty())
}

fn git_revision() -> String {
    // The start line in hub.log names the build. Only a commit or a branch switch changes it.
    // A build from tracked files that differ from the commit is marked, so tools/package.py can refuse it.
    let clean = std::process::Command::new("git")
        .args(["status", "--porcelain", "--untracked-files=no"])
        .output()
        .is_ok_and(|out| out.status.success() && out.stdout.iter().all(u8::is_ascii_whitespace));
    let hash = git(&["rev-parse", "--verify", "HEAD^{commit}"])
        .map_or_else(|| "unknown".into(), |hash| if clean { hash } else { format!("{hash}-dirty") });
    // An edit to a tracked file, or staging or stashing one, changes the mark without a commit.
    for path in git(&["ls-files", "-z"])
        .iter()
        .flat_map(|files| files.split('\0'))
        .filter(|name| !name.is_empty())
    {
        if Path::new(path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    if let Some(index) = git(&["rev-parse", "--git-path", "index"]).filter(|index| Path::new(index).exists()) {
        println!("cargo:rerun-if-changed={index}");
    }
    let branch = git(&["symbolic-ref", "-q", "HEAD"]);
    for path in [Some("HEAD"), Some("packed-refs"), Some("refs/heads"), branch.as_deref()]
        .into_iter()
        .flatten()
        .filter_map(|name| git(&["rev-parse", "--git-path", name]))
    {
        // A missing file would rerun this on every build. refs/heads catches a new loose ref after a commit.
        if Path::new(&path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    hash
}

fn source_revision(package: &Path) -> Option<String> {
    println!("cargo:rerun-if-changed=MANIFEST.json");
    let manifest = fs::read_to_string(package.join("MANIFEST.json")).ok()?;
    // The source archive's MANIFEST.json from tools/package.py writes a plain hex commit.
    let (_, field) = manifest.split_once("\"revision\"")?;
    let value = field.trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    let (revision, _) = value.split_once('"')?;
    (matches!(revision.len(), 40 | 64) && revision.bytes().all(|byte| byte.is_ascii_hexdigit())).then(|| format!("{revision}-source"))
}

fn main() {
    // An ASA client identifier is part of the resulting binary. Never put a personal API key here.
    println!("cargo:rustc-check-cfg=cfg(asa_client)");
    println!("cargo:rerun-if-changed=.cargo");
    if Path::new(".cargo/asa-client.key").is_file() {
        println!("cargo:rustc-cfg=asa_client");
    }
    let package = env::var_os("CARGO_MANIFEST_DIR").expect("Cargo did not set CARGO_MANIFEST_DIR");
    let package = Path::new(&package);
    let own_git = git(&["rev-parse", "--show-toplevel"])
        .and_then(|root| fs::canonicalize(root).ok())
        .zip(package.canonicalize().ok())
        .is_some_and(|(root, package)| root == package);
    let hash = if own_git {
        git_revision()
    } else {
        source_revision(package).unwrap_or_else(|| "unknown".into())
    };
    println!("cargo:rustc-env=HUB_GIT_HASH={hash}");
    println!(
        "cargo:rustc-env=HUB_BUILD_TARGET={}",
        env::var("TARGET").expect("Cargo did not set TARGET")
    );

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") || env::var_os("CARGO_FEATURE_DESKTOP").is_none() {
        return;
    }
    // opengl32.dll is loaded at its first use instead of at start, so on a PC with no graphics
    // card the app can load Mesa's from its `mesa` folder first (see main and mesa::load_mesa).
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bin=ark-server-hub=/DELAYLOAD:opengl32.dll");
        println!("cargo:rustc-link-arg-bin=ark-server-hub=delayimp.lib");
    }
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app.manifest");
    println!("cargo:rerun-if-changed=assets/app.ico");
    // Without the Windows SDK the app still builds, just without its version details.
    if let Err(error) = embed_resource::compile_for("assets/app.rc", ["ark-server-hub"], embed_resource::NONE).manifest_optional() {
        println!("cargo:warning=Version details were left out: {error}");
    }
}
