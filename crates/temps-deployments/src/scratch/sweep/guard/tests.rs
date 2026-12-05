// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use std::collections::BTreeMap;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::time::Duration;

const CHECKOUT: &str = "deployment-12-1700000000-0123456789ab";
const SOURCE: &str = "uploaded-source-my-app-3f2504e0-4f89-41d3-9a0c-0305e82c3301";

pub(in super::super) fn user() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// A stand-in for `/`, with a `/tmp` and a directory to lose in every place
/// that a mistake could lead to.
struct Host {
    top: PathBuf,
    /// Removes it, unless another does.
    _dir: Option<tempfile::TempDir>,
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self::at_top(dir.path().to_path_buf(), Some(dir))
    }

    /// For tests that mount something in it, which keeps it from being removed
    /// where they see it.
    fn new_in(base: &Path) -> Self {
        let number = std::fs::read_dir(base).unwrap().count();
        let top = base.join(number.to_string());
        std::fs::create_dir(&top).unwrap();
        Self::at_top(top, None)
    }

    fn at_top(top: PathBuf, dir: Option<tempfile::TempDir>) -> Self {
        let host = Self { top, _dir: dir };
        for decoy in [
            "etc",
            "tmp-x/temps-deployments",
            "var/tmp/temps-deployments",
            "tmp/temps-deployments-x",
            "tmp/temps-deployments",
            "decoy",
            "decoy/temps-deployments",
        ] {
            fill(&host.at(decoy).join(CHECKOUT));
            fill(&host.at(decoy).join(SOURCE));
        }
        fill(&host.at("tmp").join(CHECKOUT));
        fill(&host.at("tmp").join(SOURCE));
        fill(&host.at("tmp/temps-deployments/deployment-13-1700000000"));
        let tmp = std::fs::Permissions::from_mode(0o1777);
        std::fs::set_permissions(host.at("tmp"), tmp).unwrap();
        let root = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(host.at("tmp/temps-deployments"), root).unwrap();
        host
    }

    fn at(&self, path: &str) -> PathBuf {
        self.top.join(path)
    }

    fn checkout(&self) -> PathBuf {
        self.at("tmp/temps-deployments").join(CHECKOUT)
    }

    fn guard(&self) -> Guard {
        Guard::below(&self.top, user(), true)
    }

    fn proof(&self, root: LegacyRoot, name: &str) -> Proof {
        let guard = self.guard();
        let opened = guard.open_to_measure(root, name).unwrap();
        let identity = opened.identity();
        let expected = Expectation::owned_by(user());
        let contents = inspect(opened, &guard.path(root).join(name), &expected).unwrap();
        Proof {
            identity,
            fingerprint: contents.fingerprint,
        }
    }

    /// Everything there is, with what is in it.
    fn snapshot(&self) -> BTreeMap<PathBuf, String> {
        let mut found = BTreeMap::new();
        let mut pending = vec![self.top.clone()];
        while let Some(path) = pending.pop() {
            let metadata = std::fs::symlink_metadata(&path).unwrap();
            let text = if metadata.is_dir() {
                pending.extend(
                    std::fs::read_dir(&path)
                        .unwrap()
                        .map(|entry| entry.unwrap().path()),
                );
                "directory".to_string()
            } else if metadata.is_symlink() {
                format!("{:?}", std::fs::read_link(&path).unwrap())
            } else {
                std::fs::read_to_string(&path).unwrap_or_default()
            };
            found.insert(path, text);
        }
        found
    }

    /// What the checkout is called while it is removed.
    fn aside(&self) -> PathBuf {
        self.at("tmp/temps-deployments")
            .join(format!("temps-removing-{CHECKOUT}"))
    }

    /// Delete the checkout, and run `meanwhile` at `stage` of it.
    fn delete_while(
        &self,
        guard: &Guard,
        proof: &Proof,
        stage: Stage,
        meanwhile: impl FnOnce(),
    ) -> Result<(), Refusal> {
        // So that a later change has a later time, however coarse the clock.
        std::thread::sleep(Duration::from_millis(20));
        let meanwhile = std::cell::Cell::new(Some(meanwhile));
        let run = |now| {
            if now == stage {
                meanwhile.take().unwrap()();
            }
        };
        let last_look = |path: &Path| {
            assert_eq!(path, self.aside());
            run(Stage::LastLook);
            Ok(soon())
        };
        guard.delete_after(LegacyRoot::Checkouts, CHECKOUT, proof, last_look, || {
            run(Stage::Checked)
        })
    }

    fn delete(&self, proof: &Proof) -> Result<(), Refusal> {
        self.delete_while(&self.guard(), proof, Stage::Checked, || {})
    }

    /// It is refused by what is checked first, and all is as it was.
    fn assert_refused(&self, what: &str, guard: &Guard, proof: &Proof) {
        let before = self.snapshot();
        let refused = self.delete_while(guard, proof, Stage::LastLook, || {
            panic!("{what}: too late to be refused")
        });
        assert!(refused.is_err(), "{what}");
        assert!(before == self.snapshot(), "{what}");
    }
}

fn fill(path: &Path) {
    std::fs::create_dir_all(path.join("repository/src")).unwrap();
    std::fs::write(path.join("repository/src/main.go"), "package main").unwrap();
    std::fs::write(path.join("repository/README"), "x").unwrap();
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(3600)
}

/// When something happens that a removal must notice.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Stage {
    /// It is renamed, and not checked again yet.
    LastLook,
    /// All is checked, nothing is removed yet.
    Checked,
}

const STAGES: [Stage; 2] = [Stage::LastLook, Stage::Checked];

fn never(_: &Path) -> Result<Instant, KeptReason> {
    panic!("it should have been refused before it was renamed")
}

/// Linux before 5.8 does not tell a bind mount of `/tmp` from `/tmp` itself,
/// so nothing is removed there. Simulated, to run on any kernel.
#[test]
fn on_a_kernel_that_does_not_tell_mounts_apart_nothing_is_removed() {
    let host = Host::new();
    let before = host.snapshot();
    let guard = host.guard().without_mount_ids();
    for (root, name) in [
        (LegacyRoot::Checkouts, CHECKOUT),
        (LegacyRoot::Sources, SOURCE),
    ] {
        let proof = host.proof(root, name);
        let refused = guard.delete(root, name, &proof, never);
        match refused {
            Err(Refusal::Unsafe { path, why }) => {
                assert_eq!(path, host.at("tmp"));
                assert_eq!(why, "is on a mount this kernel does not tell apart");
            }
            other => panic!("{name}: {other:?}"),
        }
    }
    assert!(before == host.snapshot());
}

#[test]
fn the_roots_are_constants_below_tmp() {
    let guard = Guard::for_host();
    assert_eq!(
        guard.path(LegacyRoot::Checkouts),
        Path::new("/tmp/temps-deployments")
    );
    assert_eq!(guard.path(LegacyRoot::Sources), Path::new("/tmp"));
    for root in LegacyRoot::ALL {
        assert_eq!(root.components()[0], "tmp");
    }
    assert_eq!(guard.owner(), 0);
    assert_eq!(guard.privileged, user() == 0);
}

/// An eligible directory goes, and nothing beside it, above it, or where a
/// link in it leads.
#[test]
fn removes_exactly_the_named_directory() {
    if !kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    symlink(host.at("decoy"), host.checkout().join("repository/link")).unwrap();
    symlink("/tmp", host.checkout().join("repository/absolute")).unwrap();
    let mut expected = host.snapshot();
    expected.retain(|path, _| !path.starts_with(host.checkout()));
    let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
    host.delete(&proof).unwrap();
    assert!(expected == host.snapshot());

    let source = host.at("tmp").join(SOURCE);
    expected.retain(|path, _| !path.starts_with(&source));
    let proof = host.proof(LegacyRoot::Sources, SOURCE);
    host.guard()
        .delete(LegacyRoot::Sources, SOURCE, &proof, |_| Ok(soon()))
        .unwrap();
    assert!(expected == host.snapshot());
    assert!(host.at("tmp/temps-deployments").is_dir());
}

#[test]
fn no_hostile_name_reaches_the_filesystem() {
    if !kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let before = host.snapshot();
    let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
    let decoy = host.at("decoy").display().to_string();
    let fragments = [
        "",
        ".",
        "..",
        "/",
        "\0",
        "\n",
        " ",
        "*",
        "~",
        "%2e%2e%2f",
        "tmp",
        "etc",
        "-x",
        "deployment-",
        "uploaded-source-",
        CHECKOUT,
        SOURCE,
        &decoy,
        "é",
        "\u{202e}",
    ];
    let mut tried = 0;
    for root in LegacyRoot::ALL {
        let valid = match root {
            LegacyRoot::Checkouts => CHECKOUT,
            LegacyRoot::Sources => SOURCE,
        };
        for a in fragments {
            for b in fragments {
                for c in fragments {
                    let name = format!("{a}{b}{c}");
                    if name == valid {
                        continue;
                    }
                    let refused = host.guard().delete(root, &name, &proof, never);
                    let is_refused = match &refused {
                        Err(Refusal::Name { .. }) => true,
                        // The rest of a name may be anything Temps allows.
                        Err(Refusal::Unchecked { source, .. }) => {
                            root.parse(&name).is_some()
                                && !name.contains(['/', '\0'])
                                && source.kind() == std::io::ErrorKind::NotFound
                        }
                        _ => false,
                    };
                    assert!(is_refused, "{root:?} {name:?}: {refused:?}");
                    tried += 1;
                }
            }
        }
    }
    assert!(tried > 10_000, "{tried}");
    assert!(before == host.snapshot());
}

/// Whatever a name looks like, it is one component.
#[test]
fn only_a_single_component_is_ever_opened() {
    let top = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(top.path().join("a/b")).unwrap();
    let opened = Dir::open_path(top.path()).unwrap();
    for name in ["", ".", "..", "/", "a/b", "a/", "/a", "a/..", "a\0", "../a"] {
        let name = OsStr::new(name);
        assert!(opened.open(name).is_err(), "{name:?}");
        assert!(opened.stat(name).is_err(), "{name:?}");
        assert!(opened.remove_dir(name).is_err(), "{name:?}");
        assert!(opened.remove_file(name).is_err(), "{name:?}");
    }
    assert!(opened.open(OsStr::new("a")).is_ok());
}

#[test]
fn names_are_matched_exactly() {
    let parsed = DirName::parse("deployment-42-1700000000-0123456789ab").unwrap();
    assert_eq!(
        (parsed.deployment_id, parsed.created_at_unix),
        (42, 1_700_000_000)
    );
    // Before the nonce was added.
    assert!(DirName::parse("deployment-42-1700000000").is_some());
    for name in [
        "",
        "deployment-",
        "deployment-42",
        "deployment-42-",
        "deployment-42-1700000000-",
        "deployment-42-1700000000-0123456789a",
        "deployment-42-1700000000-0123456789abc",
        "deployment-42-1700000000-0123456789AB",
        "deployment-42-1700000000-0123456789ab-x",
        "deployment-042-1700000000",
        "deployment-+42-1700000000",
        "deployment--42-1700000000",
        "deployment-42-17000000x0",
        "deployment-99999999999-1700000000",
        "my-deployment-42-1700000000",
        "deployment-42-1700000000 ",
        SOURCE,
    ] {
        assert!(LegacyRoot::Checkouts.parse(name).is_none(), "{name:?}");
    }
    assert!(LegacyRoot::Sources.parse(SOURCE).is_some());
    for name in [
        "uploaded-source-my-app",
        "uploaded-source--3f2504e0-4f89-41d3-9a0c-0305e82c3301",
        "uploaded-source-app-3F2504E0-4F89-41D3-9A0C-0305E82C3301",
        "uploaded-source-app-3f2504e04f8941d39a0c0305e82c3301",
        "uploaded-source-a/b-3f2504e0-4f89-41d3-9a0c-0305e82c3301",
        "uploaded-source-..-3f2504e0-4f89-41d3-9a0c-0305e82c3301",
        "uploaded-source-é-3f2504e0-4f89-41d3-9a0c-0305e82c3301",
        CHECKOUT,
        "temps-deployments",
    ] {
        assert!(LegacyRoot::Sources.parse(name).is_none(), "{name:?}");
    }
}

/// Also when the link leads to a directory of the very same name.
#[test]
fn a_link_on_the_way_is_refused() {
    for level in ["tmp", "tmp/temps-deployments"] {
        let host = Host::new();
        let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
        let (path, moved) = (host.at(level), host.at("moved"));
        std::fs::rename(&path, &moved).unwrap();
        symlink(&moved, &path).unwrap();
        host.assert_refused(level, &host.guard(), &proof);
        let listed = host.guard().names(LegacyRoot::Checkouts, 10);
        assert!(listed.is_err(), "{level}: {listed:?}");
    }
    let host = Host::new();
    let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
    std::fs::rename(host.checkout(), host.at("moved")).unwrap();
    symlink(host.at("moved"), host.checkout()).unwrap();
    host.assert_refused("entry", &host.guard(), &proof);
    std::fs::remove_file(host.checkout()).unwrap();
    std::fs::write(host.checkout(), "x").unwrap();
    host.assert_refused("file", &host.guard(), &proof);
}

#[test]
fn what_is_not_what_was_proven_is_refused() {
    let host = Host::new();
    let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
    std::fs::rename(host.checkout(), host.at("moved")).unwrap();
    // So that a later change has a later time, however coarse the clock.
    std::thread::sleep(Duration::from_millis(20));
    fill(&host.checkout());
    let found = host.proof(LegacyRoot::Checkouts, CHECKOUT);
    let another_directory = Proof {
        identity: proof.identity,
        ..found
    };
    host.assert_refused("another directory", &host.guard(), &another_directory);
    let other_contents = Proof {
        identity: found.identity,
        ..proof
    };
    host.assert_refused("other contents", &host.guard(), &other_contents);

    type Write = fn(&Path);
    let writes: [(&str, Write); 3] = [
        ("a new empty file", |path| {
            std::fs::write(path.join("repository/PG_VERSION"), "").unwrap()
        }),
        ("other bytes of the same length", |path| {
            std::fs::write(path.join("repository/README"), "y").unwrap()
        }),
        ("a moved file", |path| {
            std::fs::rename(path.join("repository/README"), path.join("moved")).unwrap()
        }),
    ];
    for (what, write) in writes {
        let host = Host::new();
        let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
        std::thread::sleep(Duration::from_millis(20));
        write(&host.checkout());
        host.assert_refused(what, &host.guard(), &proof);
    }
}

#[test]
fn only_root_removes_and_only_what_is_its_own() {
    let host = Host::new();
    let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
    let top = &host.top;
    let other = Guard::below(top, user(), false);
    let refused = other.delete(LegacyRoot::Checkouts, CHECKOUT, &proof, never);
    assert!(matches!(refused, Err(Refusal::NotRoot)), "{refused:?}");
    let another = Guard::below(top, user() + 1, true);
    host.assert_refused("another owner", &another, &proof);
}

/// Every level belongs to the right user, or nothing is removed. Giving one
/// away takes root.
#[test]
fn another_owner_at_any_level_is_refused() {
    if user() != 0 {
        crate::scratch::cannot_run_without_root("not running as root");
        return;
    }
    for level in [
        "tmp",
        "tmp/temps-deployments",
        "tmp/temps-deployments/deployment-12-1700000000-0123456789ab",
        "tmp/temps-deployments/deployment-12-1700000000-0123456789ab/repository/src",
        "tmp/temps-deployments/deployment-12-1700000000-0123456789ab/repository/src/main.go",
    ] {
        let host = Host::new();
        std::os::unix::fs::lchown(host.at(level), Some(4242), None).unwrap();
        let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
        host.assert_refused(level, &host.guard(), &proof);

        // Also when it is given away later, and then it gets its name back.
        let after = level.replace(CHECKOUT, &format!("temps-removing-{CHECKOUT}"));
        for stage in STAGES {
            let host = Host::new();
            let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
            let before = host.snapshot();
            let refused = host.delete_while(&host.guard(), &proof, stage, || {
                std::os::unix::fs::lchown(host.at(&after), Some(4242), None).unwrap();
            });
            assert!(refused.is_err(), "{level}");
            assert!(host.at(level).exists(), "{level}");
            // What comes before it in the directory may be gone by then.
            if stage == Stage::LastLook || !level.contains("repository") {
                assert!(before == host.snapshot(), "{level}");
            }
        }
    }
}

#[test]
fn a_directory_replaced_between_looking_and_opening_is_not_opened() {
    let host = Host::new();
    let name = OsStr::new(CHECKOUT);
    let parent = Dir::open_path(&host.at("tmp/temps-deployments")).unwrap();
    let entry = parent.stat(name).unwrap();
    assert!(parent.open_entry(name, &entry).is_ok());
    std::fs::rename(host.checkout(), host.at("moved")).unwrap();
    fill(&host.checkout());
    assert!(parent.open_entry(name, &entry).is_err());
}

#[test]
fn a_root_whose_entries_others_can_rename_is_refused() {
    if !kernel_tells_mounts_apart() {
        return;
    }
    for level in ["tmp", "tmp/temps-deployments"] {
        for (mode, refused) in [
            (0o777, true),
            (0o775, true),
            (0o1777, false),
            (0o755, false),
        ] {
            let host = Host::new();
            let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
            let permissions = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(host.at(level), permissions).unwrap();
            if refused {
                host.assert_refused(level, &host.guard(), &proof);
            } else {
                host.delete(&proof).unwrap();
                assert!(!host.checkout().exists());
            }
        }
    }
}

/// After it was renamed, before and after it is checked, at every level.
#[test]
fn a_directory_swapped_for_another_or_a_link_leads_nowhere() {
    if !kernel_tells_mounts_apart() {
        return;
    }
    let aside = format!("temps-removing-{CHECKOUT}");
    for level in [
        "tmp".to_string(),
        "tmp/temps-deployments".to_string(),
        format!("tmp/temps-deployments/{aside}"),
        format!("tmp/temps-deployments/{aside}/repository"),
        format!("tmp/temps-deployments/{aside}/repository/src"),
    ] {
        for (stage, link) in STAGES
            .into_iter()
            .flat_map(|stage| [(stage, true), (stage, false)])
        {
            let what = format!("{level} {stage:?} {link}");
            let host = Host::new();
            let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
            let before = host.snapshot();
            let swapped = host.at(&level);
            let removed = host.delete_while(&host.guard(), &proof, stage, || {
                std::fs::rename(&swapped, host.at("moved")).unwrap();
                if link {
                    symlink(host.at("decoy"), &swapped).unwrap();
                } else {
                    fill(&swapped);
                }
            });
            assert!(removed.is_err(), "{what}");
            let after = host.snapshot();
            let original = host.at(&level.replace(&aside, CHECKOUT));
            for (path, text) in before {
                let now = match path.strip_prefix(&original) {
                    Ok(rest) => host.at("moved").join(rest),
                    Err(_) => path,
                };
                assert_eq!(after.get(&now), Some(&text), "{what}: {}", now.display());
            }
            if swapped == host.aside() {
                // Nor does it get the name of what it took the place of.
                assert!(std::fs::symlink_metadata(&swapped).is_ok(), "{what}");
                assert!(!original.exists(), "{what}");
            }
            if !link {
                let filled = [&swapped, &original].map(|path| path.join("repository/README"));
                assert!(filled.iter().any(|path| path.exists()), "{what}");
            }
        }
    }
}

/// Whoever uses the name meanwhile makes a directory of their own, which is
/// neither removed nor replaced.
#[test]
fn what_takes_the_name_of_a_directory_that_is_removed_stays() {
    if !kernel_tells_mounts_apart() {
        return;
    }
    for (doubt, empty) in [(false, false), (false, true), (true, false), (true, true)] {
        let host = Host::new();
        let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
        let inode = std::cell::Cell::new(0);
        let last_look = |_: &Path| {
            std::fs::create_dir(host.checkout()).unwrap();
            if !empty {
                std::fs::write(host.checkout().join("mine"), "x").unwrap();
            }
            inode.set(std::fs::metadata(host.checkout()).unwrap().ino());
            if doubt {
                return Err(KeptReason::Mounted);
            }
            Ok(soon())
        };
        let removed = host
            .guard()
            .delete(LegacyRoot::Checkouts, CHECKOUT, &proof, last_look);
        let now = std::fs::metadata(host.checkout()).unwrap().ino();
        assert_eq!(now, inode.get());
        assert_eq!(host.checkout().join("mine").exists(), !empty);
        assert_eq!(host.aside().join("repository/README").exists(), doubt);
        match removed {
            Ok(()) => {
                assert!(!doubt);
                assert!(!host.aside().exists());
            }
            Err(refusal) => {
                assert!(doubt, "{refusal}");
                assert!(matches!(refusal, Refusal::SetAside { .. }), "{refusal}");
                let text = refusal.to_string();
                assert!(text.contains("temps-removing-"), "{text}");
            }
        }
    }
}

/// Nothing there was called that before.
#[test]
fn a_directory_is_never_set_aside_over_another() {
    let host = Host::new();
    let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
    // Renaming replaces an empty directory, if nothing forbids it.
    std::fs::create_dir(host.aside()).unwrap();
    host.assert_refused("the name is taken", &host.guard(), &proof);
    fill(&host.aside());
    host.assert_refused("the name is taken", &host.guard(), &proof);
}

#[test]
fn in_doubt_a_directory_gets_its_name_back() {
    if !kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
    let before = host.snapshot();
    let last_look = |aside: &Path| {
        assert!(!host.checkout().exists());
        assert!(aside.join("repository/README").exists());
        Err(KeptReason::Mounted)
    };
    let refused = host
        .guard()
        .delete(LegacyRoot::Checkouts, CHECKOUT, &proof, last_look);
    let is_kept = |refused| {
        matches!(
            refused,
            Err(Refusal::Kept {
                reason: KeptReason::Mounted,
                ..
            })
        )
    };
    assert!(is_kept(refused));
    assert!(before == host.snapshot());
    // It is another one now, as far as anybody can tell.
    host.assert_refused("renamed", &host.guard(), &proof);
}

/// A process that was killed leaves it renamed, whole or in part.
#[test]
fn what_was_set_aside_gets_its_name_back() {
    if !kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let guard = host.guard();
    let before = host.snapshot();
    std::fs::rename(host.checkout(), host.aside()).unwrap();
    let source = host.at("tmp").join(SOURCE);
    let source_aside = host.at("tmp").join(format!("temps-removing-{SOURCE}"));
    std::fs::rename(source, source_aside).unwrap();
    for root in LegacyRoot::ALL {
        let names = guard.names(root, 10).unwrap();
        assert!(!names.iter().any(|name| name.contains("removing")));
        assert!(guard.recover(root, 10).is_empty());
    }
    assert!(before == host.snapshot());

    // Not over another one, not as another user, and nothing else.
    fill(&host.aside());
    std::fs::write(host.aside().join("only here"), "x").unwrap();
    fill(&host.at("tmp/temps-deployments/temps-removing-notes"));
    symlink(
        host.at("decoy"),
        host.at("tmp/temps-deployments/temps-removing-deployment-14-1700000000"),
    )
    .unwrap();
    let before = host.snapshot();
    let refused = guard.recover(LegacyRoot::Checkouts, 10);
    assert_eq!(refused.len(), 2, "{refused:?}");
    let of_taken = refused.iter().find(|(path, _)| *path == host.aside());
    assert!(matches!(of_taken, Some((_, Refusal::SetAside { .. }))));
    std::fs::remove_dir_all(host.checkout()).unwrap();
    let before_others = host.snapshot();
    for other in [
        Guard::below(&host.top, user(), false),
        Guard::below(&host.top, user() + 1, true),
    ] {
        assert_eq!(other.recover(LegacyRoot::Checkouts, 10).len(), 2);
    }
    assert!(before_others == host.snapshot());
    assert!(before.len() > before_others.len());
    let notes = host.at("tmp/temps-deployments/temps-removing-notes");
    assert!(notes.exists());
    assert_eq!(guard.recover(LegacyRoot::Checkouts, 10).len(), 1);
    assert!(host.checkout().join("only here").exists());
}

/// Also when nothing tells that anything changed, as for a job's own.
#[test]
fn a_link_is_removed_and_not_followed() {
    let host = Host::new();
    let decoy = host.at("decoy");
    let link = host.checkout().join("repository/src");
    std::fs::remove_dir_all(&link).unwrap();
    symlink(&decoy, &link).unwrap();
    let mut opened = Dir::open_path(&host.checkout()).unwrap();
    let entry = opened.stat(OsStr::new("repository")).unwrap();
    assert_eq!(entry.kind, Kind::Directory);
    opened.remove_contents(&Removal::default()).unwrap();
    assert!(!host.checkout().join("repository").exists());
    assert!(decoy.join(CHECKOUT).join("repository/README").exists());
}

/// Whatever was checked before: each entry is looked at as it is removed.
#[test]
fn an_entry_that_is_not_as_it_was_checked_is_not_removed() {
    let host = Host::new();
    let path = host.checkout().join("repository");
    let of_another = Removal {
        owner: Some(user() + 1),
        ..Default::default()
    };
    let changed = Removal {
        unchanged_since: Some(std::time::SystemTime::UNIX_EPOCH),
        ..Default::default()
    };
    let before = host.snapshot();
    for removal in [of_another, changed] {
        for directory in [&path, &path.join("src"), &host.checkout()] {
            let mut opened = Dir::open_path(directory).unwrap();
            assert!(opened.remove_contents(&removal).is_err());
        }
    }
    assert!(before == host.snapshot());
}

#[test]
fn what_is_written_while_it_is_removed_stops_the_removal() {
    if !kernel_tells_mounts_apart() {
        return;
    }
    type Write = fn(&Path);
    let writes: [(&str, Write); 4] = [
        ("new", |path| std::fs::write(path, "data").unwrap()),
        ("repository/src/main.go", |path| {
            std::fs::write(path, "data").unwrap()
        }),
        ("repository/src/new", |path| {
            std::fs::write(path, "data").unwrap()
        }),
        ("repository/moved", |path| {
            let elsewhere = path.parent().unwrap().join("src/main.go");
            std::fs::write(&elsewhere, "data").unwrap();
            std::fs::rename(elsewhere, path).unwrap()
        }),
    ];
    for (name, write) in writes {
        for stage in STAGES {
            let host = Host::new();
            let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
            let mut before = host.snapshot();
            let removed = host.delete_while(&host.guard(), &proof, stage, || {
                write(&host.aside().join(name))
            });
            assert!(removed.is_err(), "{name} {stage:?}");
            let written = host.checkout().join(name);
            assert_eq!(std::fs::read_to_string(&written).unwrap(), "data");
            // Nothing else either, where it is seen before anything is removed.
            if stage == Stage::LastLook || name == "new" {
                let mut after = host.snapshot();
                for path in [&written, &host.checkout().join("repository/src/main.go")] {
                    before.remove(path);
                    after.remove(path);
                }
                assert!(before == after, "{name} {stage:?}");
            }
        }
    }
}

/// Not in it, but to it.
#[test]
fn a_directory_that_changes_itself_after_the_checks_is_not_removed() {
    if !kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
    let before = host.snapshot();
    let removed = host.delete_while(&host.guard(), &proof, Stage::Checked, || {
        // Later than the rename, which is a change too.
        std::thread::sleep(Duration::from_millis(20));
        let mode = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(host.aside(), mode).unwrap();
    });
    assert!(
        matches!(removed, Err(Refusal::Changed { .. })),
        "{removed:?}"
    );
    assert!(before == host.snapshot());
}

#[test]
fn nothing_is_removed_after_the_deadline() {
    if !kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
    let before = host.snapshot();
    let past = |_: &Path| Ok(Instant::now());
    let refused = host
        .guard()
        .delete(LegacyRoot::Checkouts, CHECKOUT, &proof, past);
    assert!(
        matches!(refused, Err(Refusal::TooSlow { .. })),
        "{refused:?}"
    );
    assert!(before == host.snapshot());
}

#[test]
fn a_root_that_is_not_there_holds_nothing() {
    let top = tempfile::tempdir().unwrap();
    let guard = Guard::below(top.path(), user(), true);
    for root in LegacyRoot::ALL {
        assert_eq!(guard.names(root, 10).unwrap(), Vec::<String>::new());
    }
    let host = Host::new();
    let mut names = host.guard().names(LegacyRoot::Checkouts, 10).unwrap();
    names.sort();
    assert_eq!(
        names,
        [
            "deployment-12-1700000000-0123456789ab",
            "deployment-13-1700000000"
        ]
    );
    assert_eq!(
        host.guard().names(LegacyRoot::Sources, 10).unwrap(),
        [SOURCE]
    );
    assert_eq!(
        host.guard().names(LegacyRoot::Checkouts, 1).unwrap().len(),
        1
    );
}

/// The sweep has one function that removes, and it is here.
#[test]
fn nothing_else_in_the_sweep_removes_anything() {
    let sources = [
        ("sweep.rs", include_str!("../../sweep.rs")),
        ("host_use.rs", include_str!("../host_use.rs")),
        ("inspect.rs", include_str!("../inspect.rs")),
        ("notice.rs", include_str!("../notice.rs")),
        ("records.rs", include_str!("../records.rs")),
    ];
    let words = [
        "remove_dir",
        "remove_file",
        "remove_contents",
        "Removal",
        "unlink",
        "rename(",
        "rmdir",
        "set_len",
        "truncate",
        "temp_dir",
        "TMPDIR",
        "env::var",
        "Command",
    ];
    for (file, source) in sources {
        for word in words {
            assert!(!source.contains(word), "{file} has '{word}'");
        }
    }
    let here = include_str!("../guard.rs");
    assert_eq!(here.matches(".remove_contents(").count(), 1);
    assert_eq!(here.matches(".remove_dir(").count(), 1);
    // To set it aside, to give it back its name, and after a crash.
    assert_eq!(here.matches(".rename_to_new(").count(), 3);
    for word in ["std::fs::", "temp_dir", "TMPDIR", "env::", "remove_file"] {
        assert!(!here.contains(word), "guard.rs has '{word}'");
    }
}

fn mount(source: &Path, target: &Path, kind: &str, flags: libc::c_ulong) {
    let text = |path: &OsStr| CString::new(path.as_bytes()).unwrap();
    let (source, target) = (text(source.as_os_str()), text(target.as_os_str()));
    let kind = CString::new(kind).unwrap();
    // SAFETY: all pointers are valid C strings for the duration of the call.
    let done = unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            kind.as_ptr(),
            flags,
            std::ptr::null(),
        )
    };
    assert_eq!(done, 0, "{}", std::io::Error::last_os_error());
}

fn bind(source: &Path, target: &Path) {
    mount(source, target, "", libc::MS_BIND);
}

/// Run `test` in a mount namespace of its own, which takes root and ends with
/// its mounts. They are not seen here, where its directory is removed.
fn with_mounts(test: impl FnOnce(&Path) + Send) {
    let base = tempfile::tempdir().unwrap();
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                // SAFETY: affects only this thread, which ends with the test.
                if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 {
                    crate::scratch::cannot_run_without_root("mounts need root");
                    return;
                }
                let private = libc::MS_REC | libc::MS_PRIVATE;
                mount(Path::new("none"), Path::new("/"), "", private);
                test(base.path());
            })
            .join()
            .unwrap();
    });
}

#[test]
fn a_mount_anywhere_is_refused() {
    with_mounts(|base| {
        type Cover = fn(&Host);
        let covers: [(&str, Cover); 7] = [
            ("a filesystem in the directory", |host| {
                let target = host.checkout().join("repository/src");
                mount(Path::new("none"), &target, "tmpfs", 0);
                std::fs::write(target.join("data"), "x").unwrap();
            }),
            ("a bind mount of the same filesystem", |host| {
                bind(&host.at("decoy"), &host.checkout().join("repository/src"));
            }),
            ("a bind mount of a file", |host| {
                let file = host.checkout().join("repository/README");
                bind(
                    &host.at("decoy").join(CHECKOUT).join("repository/README"),
                    &file,
                );
            }),
            ("a bind mount of the directory to itself", |host| {
                bind(&host.checkout(), &host.checkout());
            }),
            ("a bind mount over the root", |host| {
                let root = host.at("tmp/temps-deployments");
                bind(&root, &root);
            }),
            ("a bind mount over /tmp", |host| {
                bind(&host.at("tmp"), &host.at("tmp"));
            }),
            ("a filesystem over the directory", |host| {
                mount(Path::new("none"), &host.checkout(), "tmpfs", 0);
                fill(&host.checkout());
            }),
        ];
        for (what, cover) in covers {
            let host = Host::new_in(base);
            let before = host.proof(LegacyRoot::Checkouts, CHECKOUT);
            cover(&host);
            host.assert_refused(what, &host.guard(), &before);
            // Nor is a proof of what is mounted there of any use.
            let guard = host.guard();
            if let Ok(opened) = guard.open_to_measure(LegacyRoot::Checkouts, CHECKOUT) {
                let covered = opened.identity() != before.identity;
                let opened = guard.open(LegacyRoot::Checkouts, CHECKOUT);
                assert_eq!(opened.is_err(), covered, "{what}");
                if covered {
                    let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
                    host.assert_refused(what, &guard, &proof);
                }
            }
        }
    });
}

/// What is mounted after it was renamed is neither entered nor removed.
#[test]
fn a_mount_made_while_it_is_removed_is_not_entered() {
    with_mounts(|base| {
        for level in ["", "repository", "repository/src"] {
            for stage in STAGES {
                let host = Host::new_in(base);
                let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
                let removed = host.delete_while(&host.guard(), &proof, stage, || {
                    bind(&host.at("decoy"), &host.aside().join(level));
                });
                assert!(removed.is_err(), "{level}");
                for name in [CHECKOUT, SOURCE] {
                    let file = host.at("decoy").join(name).join("repository/src/main.go");
                    assert!(file.exists(), "{level}");
                }
            }
        }
    });
}

/// `/tmp` may be a filesystem of its own, if that is all it is.
#[test]
fn a_tmp_that_is_its_own_filesystem_is_accepted_and_a_bind_mount_is_not() {
    with_mounts(|base| {
        let own = |host: &Host| {
            mount(Path::new("none"), &host.at("tmp"), "tmpfs", 0);
            let sticky = std::fs::Permissions::from_mode(0o1777);
            std::fs::set_permissions(host.at("tmp"), sticky).unwrap();
            fill(&host.checkout());
        };
        let host = Host::new_in(base);
        own(&host);
        let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
        host.delete(&proof).unwrap();
        assert!(!host.checkout().exists() && host.at("tmp/temps-deployments").is_dir());

        // The same one, but also seen from elsewhere.
        let host = Host::new_in(base);
        own(&host);
        bind(&host.at("tmp"), &host.at("etc"));
        let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
        host.assert_refused("mounted twice", &host.guard(), &proof);

        // A directory of another filesystem, as systemd's PrivateTmp mounts.
        let host = Host::new_in(base);
        let other = host.at("etc");
        mount(Path::new("none"), &other, "tmpfs", 0);
        std::fs::create_dir(other.join("tmp")).unwrap();
        bind(&other.join("tmp"), &host.at("tmp"));
        std::fs::set_permissions(host.at("tmp"), std::fs::Permissions::from_mode(0o1777)).unwrap();
        fill(&host.checkout());
        let target = CString::new(other.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid C string for the duration of the call.
        assert_eq!(
            unsafe { libc::umount2(target.as_ptr(), libc::MNT_DETACH) },
            0
        );
        let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
        host.assert_refused("private", &host.guard(), &proof);
        assert_ne!(
            std::fs::metadata(host.at("tmp")).unwrap().dev(),
            std::fs::metadata(&host.top).unwrap().dev()
        );
    });
}

/// Nor does the job that created a directory enter what is mounted in it.
#[test]
fn a_job_removes_its_directory_but_nothing_mounted_in_it() {
    with_mounts(|base| {
        let host = Host::new_in(base);
        let root = host.at("data");
        let dir = super::super::super::create_dir(&root, 1, false).unwrap();
        for (name, file) in [("filesystem", "kept"), ("bind", "repository/README")] {
            let target = dir.path().join(name);
            std::fs::create_dir(&target).unwrap();
            match name {
                "bind" => bind(&host.checkout(), &target),
                _ => {
                    mount(Path::new("none"), &target, "tmpfs", 0);
                    std::fs::write(target.join(file), "x").unwrap();
                }
            }
        }
        std::fs::write(dir.path().join("removable"), "x").unwrap();
        assert!(dir.take().unwrap().remove().is_err());
        assert!(dir.path().join("filesystem/kept").exists());
        assert!(host.checkout().join("repository/README").exists());
        // Where the kernel does not tell mounts apart, nothing is entered.
        let told_apart = Dir::open_path(base).unwrap().identity().mount.is_some();
        assert_eq!(dir.path().join("removable").exists(), !told_apart);
    });
}
