// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::disallowed_methods,
    reason = "build script: panicking is how a build script reports failure, and it reads the variables Cargo sets for it"
)]
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    // Set git version information
    set_git_version_info();

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let dist_dir = manifest_dir.join("dist");

    // These must be emitted on EVERY path, including the skip paths below —
    // otherwise a debug build that skipped the web build never reruns when
    // FORCE_WEB_BUILD is set later, and the flag silently does nothing.
    println!("cargo:rerun-if-env-changed=SKIP_WEB_BUILD");
    println!("cargo:rerun-if-env-changed=FORCE_WEB_BUILD");

    // Allow skipping web build during development
    if env::var("SKIP_WEB_BUILD").is_ok() {
        println!("cargo:warning=Skipping web build (SKIP_WEB_BUILD is set)");
        ensure_placeholder_dist(&dist_dir);
        return;
    }

    // Only build web in release mode by default (unless FORCE_WEB_BUILD is set)
    let profile = env::var("PROFILE").unwrap_or_default();
    if profile == "debug" && env::var("FORCE_WEB_BUILD").is_err() {
        println!("cargo:warning=Skipping web build in debug mode (use FORCE_WEB_BUILD=1 to build)");
        ensure_placeholder_dist(&dist_dir);
        return;
    }

    let workspace_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("Failed to get workspace root");

    let web_dir = workspace_root.join("web");

    if !web_dir.exists() {
        println!(
            "cargo:warning=Web directory not found at {}, skipping web build",
            web_dir.display()
        );
        return;
    }

    // Tell Cargo when to rebuild
    println!("cargo:rerun-if-changed={}/package.json", web_dir.display());
    println!("cargo:rerun-if-changed={}/src", web_dir.display());
    println!("cargo:rerun-if-changed={}/public", web_dir.display());
    println!(
        "cargo:rerun-if-changed={}/rsbuild.config.ts",
        web_dir.display()
    );
    // The web build bundles the changelog as the console's "What's new" page.
    println!(
        "cargo:rerun-if-changed={}/CHANGELOG.md",
        workspace_root.display()
    );
    println!("cargo:rerun-if-env-changed=SKIP_WEB_BUILD");
    println!("cargo:rerun-if-env-changed=FORCE_WEB_BUILD");
    println!("cargo:rerun-if-env-changed=TEMPS_VERSION");

    build_web(&web_dir, &dist_dir);
}

/// `git describe` pattern for server release tags (`v0.1.0`, `v0.1.0-rc.1`,
/// nightlies). The repository also carries `libraries/v*` and `sdk/*` tags,
/// often on the newest commit of `main`; a build from there must not call
/// itself `libraries/v0.1.0-beta.66`.
const SERVER_TAG_PATTERN: &str = "v[0-9]*";

fn set_git_version_info() {
    // Get git commit hash
    let commit_hash = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .and_then(|output| {
            if output.status.success() {
                String::from_utf8(output.stdout).ok()
            } else {
                None
            }
        })
        .unwrap_or_else(|| "unknown".to_string())
        .trim()
        .to_string();

    // Get git tag (if on a tag)
    let git_tag = Command::new("git")
        .args([
            "describe",
            "--tags",
            "--exact-match",
            "--match",
            SERVER_TAG_PATTERN,
        ])
        .output()
        .ok()
        .and_then(|output| {
            if output.status.success() {
                String::from_utf8(output.stdout).ok()
            } else {
                None
            }
        })
        .map(|s| s.trim().to_string());

    // Get the most recent tag
    let latest_tag = Command::new("git")
        .args([
            "describe",
            "--tags",
            "--abbrev=0",
            "--match",
            SERVER_TAG_PATTERN,
        ])
        .output()
        .ok()
        .and_then(|output| {
            if output.status.success() {
                String::from_utf8(output.stdout).ok()
            } else {
                None
            }
        })
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string()));

    // The release workflow passes the tag it is publishing as TEMPS_VERSION
    // (the same value the web console is built with). Prefer it over `git
    // describe --exact-match`, which picks an arbitrary tag when several
    // point at one commit -- e.g. a nightly and a beta cut from the same
    // `main` SHA -- and would make the binary, `temps doctor` and the
    // console disagree about which release is running. Anything that is not
    // a release tag (a branch name on a dry run, unset locally) is ignored.
    println!("cargo:rerun-if-env-changed=TEMPS_VERSION");
    let ci_tag = env::var("TEMPS_VERSION")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| is_release_tag(value));
    let git_tag = ci_tag.clone().or(git_tag);
    let latest_tag = ci_tag.unwrap_or(latest_tag);

    // Get build timestamp
    let build_time = chrono::Utc::now()
        .format("%Y-%m-%d %H:%M:%S UTC")
        .to_string();

    // Build version string
    let version = if let Some(tag) = git_tag {
        // On a tag: use tag + commit + build time
        format!("{} ({}) built {}", tag, commit_hash, build_time)
    } else {
        // Not on a tag: use latest tag + commit + build time
        format!("{}-{} built {}", latest_tag, commit_hash, build_time)
    };

    // Set environment variables for the binary to use
    println!("cargo:rustc-env=TEMPS_VERSION={}", version);
    println!("cargo:rustc-env=GIT_COMMIT={}", commit_hash);
    println!("cargo:rustc-env=GIT_TAG={}", latest_tag);
    println!("cargo:rustc-env=BUILD_TIME={}", build_time);

    // Only track git state changes in release mode to avoid constant rebuilds in debug
    let profile = env::var("PROFILE").unwrap_or_default();
    if profile == "release" {
        // Rerun if git state changes (release builds should have accurate version info)
        println!("cargo:rerun-if-changed=../.git/HEAD");
        println!("cargo:rerun-if-changed=../.git/refs");
    }
}

/// `v<major>.<minor>.<patch>[-<prerelease>]`, the shape release.yml accepts
/// (see .github/scripts/validate-release-ref.sh).
fn is_release_tag(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('v') else {
        return false;
    };
    let (core, pre) = match rest.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (rest, None),
    };
    let numeric = core.split('.').collect::<Vec<_>>();
    let core_ok = numeric.len() == 3
        && numeric
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    let pre_ok = pre.is_none_or(|pre| {
        !pre.is_empty()
            && pre
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    });
    core_ok && pre_ok
}

fn build_web(web_dir: &std::path::Path, dist_dir: &std::path::Path) {
    println!("cargo:warning=Building web UI at {}...", web_dir.display());

    if !check_command("bun") {
        eprintln!("ERROR: bun not found. Install from https://bun.sh");
        std::process::exit(1);
    }

    // Install dependencies
    println!("cargo:warning=Running bun install...");
    run_cmd("bun", &["install"], web_dir);

    // Build with custom output directory
    println!("cargo:warning=Running bun run build...");
    println!("cargo:warning=Output directory: {}", dist_dir.display());

    // Get version info for web build
    // Prefer TEMPS_VERSION env var (set by CI), then git tag, then fallback to Cargo version
    let git_tag = env::var("TEMPS_VERSION").ok().unwrap_or_else(|| {
        Command::new("git")
            .args([
                "describe",
                "--tags",
                "--abbrev=0",
                "--match",
                SERVER_TAG_PATTERN,
            ])
            .output()
            .ok()
            .and_then(|output| {
                if output.status.success() {
                    String::from_utf8(output.stdout).ok()
                } else {
                    None
                }
            })
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| {
                env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string())
            })
    });

    // Set RSBUILD_OUTPUT_PATH and TEMPS_VERSION environment variables for rsbuild
    let status = Command::new("bun")
        .args(["run", "build"])
        .current_dir(web_dir)
        .env("RSBUILD_OUTPUT_PATH", dist_dir)
        .env("TEMPS_VERSION", &git_tag)
        .status()
        .unwrap_or_else(|e| {
            eprintln!("Failed to execute bun run build: {}", e);
            std::process::exit(1);
        });
    println!("cargo:warning=Building web UI with version: {}", git_tag);

    if !status.success() {
        eprintln!("bun run build failed with status: {}", status);
        std::process::exit(1);
    }

    // Verify the build output exists
    if !dist_dir.exists() {
        eprintln!(
            "ERROR: Build completed but dist directory not found at {}",
            dist_dir.display()
        );
        std::process::exit(1);
    }

    // Check for index.html
    let index_html = dist_dir.join("index.html");
    if !index_html.exists() {
        eprintln!(
            "ERROR: Build completed but index.html not found at {}",
            index_html.display()
        );
        std::process::exit(1);
    }

    println!("cargo:warning=Web build complete!");
    println!(
        "cargo:warning=Static files available at: {}",
        dist_dir.display()
    );
}

fn check_command(cmd: &str) -> bool {
    Command::new(cmd).arg("--version").output().is_ok()
}

fn run_cmd(cmd: &str, args: &[&str], dir: &std::path::Path) {
    let status = Command::new(cmd)
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap_or_else(|e| {
            eprintln!("Failed to execute {} {:?}: {}", cmd, args, e);
            std::process::exit(1);
        });

    if !status.success() {
        eprintln!("{} {:?} failed with status: {}", cmd, args, status);
        std::process::exit(1);
    }
}

/// Ensure a placeholder dist directory exists for include_dir! macro
/// This prevents build errors when web build is skipped in debug mode
fn ensure_placeholder_dist(dist_dir: &std::path::Path) {
    // `dist/` is untracked, so a fresh checkout lacks it even when a restored
    // target directory says this script already ran (CI backdates unchanged
    // sources so cached units stay fresh). Watching the placeholder makes
    // Cargo rerun the script when it is missing. Only the placeholder path
    // emits this: it writes index.html once, backdated, so the script then
    // stays fresh, whereas the release path rewrites dist/ on every run and
    // would never settle.
    println!(
        "cargo:rerun-if-changed={}",
        dist_dir.join("index.html").display()
    );

    // Create dist directory if it doesn't exist
    if !dist_dir.exists() {
        fs::create_dir_all(dist_dir).unwrap_or_else(|e| {
            eprintln!("Failed to create dist directory: {}", e);
            std::process::exit(1);
        });
        println!(
            "cargo:warning=Created placeholder dist directory at {}",
            dist_dir.display()
        );
    }

    // Create a placeholder index.html if it doesn't exist
    let index_html = dist_dir.join("index.html");
    if !index_html.exists() {
        let placeholder_html = r#"<!DOCTYPE html>
<html>
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>Temps - Development Build</title>
    <style>
        body {
            font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
            display: flex;
            align-items: center;
            justify-content: center;
            height: 100vh;
            margin: 0;
            background: linear-gradient(135deg, #667eea 0%, #764ba2 100%);
            color: white;
        }
        .container {
            text-align: center;
            padding: 2rem;
            background: rgba(255, 255, 255, 0.1);
            border-radius: 1rem;
            backdrop-filter: blur(10px);
        }
        h1 { margin: 0 0 1rem 0; }
        p { margin: 0.5rem 0; opacity: 0.9; }
        code {
            background: rgba(0, 0, 0, 0.3);
            padding: 0.25rem 0.5rem;
            border-radius: 0.25rem;
            font-family: monospace;
        }
    </style>
</head>
<body>
    <div class="container">
        <h1>⚡ Temps Development Build</h1>
        <p>Web UI not built (debug mode)</p>
        <p>To build the web UI, run:</p>
        <p><code>FORCE_WEB_BUILD=1 cargo build</code></p>
        <p style="margin-top: 1.5rem; opacity: 0.7; font-size: 0.875rem;">
            Or build in release mode: <code>cargo build --release</code>
        </p>
    </div>
</body>
</html>"#;

        fs::write(&index_html, placeholder_html).unwrap_or_else(|e| {
            eprintln!("Failed to create placeholder index.html: {}", e);
            std::process::exit(1);
        });
        // Cargo compares the watched file with the time this script started,
        // so a placeholder written now would look changed and run the script,
        // and rebuild this crate, once more. Backdate it.
        if let Ok(file) = fs::File::options().write(true).open(&index_html) {
            let written_long_ago =
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800);
            let _ = file.set_modified(written_long_ago);
        }

        println!("cargo:warning=Created placeholder index.html for development");
    }
}
