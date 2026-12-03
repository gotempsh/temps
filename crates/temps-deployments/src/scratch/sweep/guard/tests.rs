// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use std::collections::BTreeMap;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

const CHECKOUT: &str = "deployment-12-1700000000-0123456789ab";
const SOURCE: &str = "uploaded-source-my-app-3f2504e0-4f89-41d3-9a0c-0305e82c3301";

pub(in super::super) fn user() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// A stand-in for `/`, with a `/tmp` and a directory to lose in every place
/// that a mistake could lead to.
struct Host {
    top: tempfile::TempDir,
}

impl Host {
    fn new() -> Self {
        let host = Self {
            top: tempfile::tempdir().unwrap(),
        };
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
        self.top.path().join(path)
    }

    fn checkout(&self) -> PathBuf {
        self.at("tmp/temps-deployments").join(CHECKOUT)
    }

    fn guard(&self) -> Guard {
        Guard::below(self.top.path(), user(), true)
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
        let mut pending = vec![self.top.path().to_path_buf()];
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

    /// Delete the checkout, which nothing but `last_look` may speak against.
    fn delete(
        &self,
        guard: &Guard,
        proof: &Proof,
        last_look: impl FnOnce() -> Result<(), KeptReason>,
    ) -> Result<(), Refusal> {
        guard.delete(LegacyRoot::Checkouts, CHECKOUT, proof, last_look)
    }

    /// It is refused, before anything is asked about it, and all is as it was.
    fn assert_refused(&self, what: &str, guard: &Guard, proof: &Proof) {
        let before = self.snapshot();
        let refused = self.delete(guard, proof, || panic!("{what}: too late to be refused"));
        assert!(refused.is_err(), "{what}");
        assert!(before == self.snapshot(), "{what}");
    }
}

fn fill(path: &Path) {
    std::fs::create_dir_all(path.join("repository/src")).unwrap();
    std::fs::write(path.join("repository/src/main.go"), "package main").unwrap();
    std::fs::write(path.join("repository/README"), "x").unwrap();
}

fn never() -> Result<(), KeptReason> {
    panic!("the name should have been refused")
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
    let host = Host::new();
    symlink(host.at("decoy"), host.checkout().join("repository/link")).unwrap();
    symlink("/tmp", host.checkout().join("repository/absolute")).unwrap();
    let mut expected = host.snapshot();
    expected.retain(|path, _| !path.starts_with(host.checkout()));
    let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
    host.delete(&host.guard(), &proof, || Ok(())).unwrap();
    assert!(expected == host.snapshot());

    let source = host.at("tmp").join(SOURCE);
    expected.retain(|path, _| !path.starts_with(&source));
    let proof = host.proof(LegacyRoot::Sources, SOURCE);
    host.guard()
        .delete(LegacyRoot::Sources, SOURCE, &proof, || Ok(()))
        .unwrap();
    assert!(expected == host.snapshot());
    assert!(host.at("tmp/temps-deployments").is_dir());
}

#[test]
fn no_hostile_name_reaches_the_filesystem() {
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
    std::thread::sleep(std::time::Duration::from_millis(20));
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
        std::thread::sleep(std::time::Duration::from_millis(20));
        write(&host.checkout());
        host.assert_refused(what, &host.guard(), &proof);
    }
}

#[test]
fn only_root_removes_and_only_what_is_its_own() {
    let host = Host::new();
    let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
    let top = host.top.path();
    let refused = host.delete(&Guard::below(top, user(), false), &proof, never);
    assert!(matches!(refused, Err(Refusal::NotRoot)), "{refused:?}");
    let another = Guard::below(top, user() + 1, true);
    host.assert_refused("another owner", &another, &proof);
}

/// Every level belongs to the right user, or nothing is removed. Giving one
/// away takes root.
#[test]
fn another_owner_at_any_level_is_refused() {
    if user() != 0 {
        println!("not running as root; skipping");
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

        // Also when it is given away after the last look.
        let host = Host::new();
        let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
        let refused = host.delete(&host.guard(), &proof, || {
            std::os::unix::fs::lchown(host.at(level), Some(4242), None).unwrap();
            Ok(())
        });
        assert!(refused.is_err(), "{level}");
        assert!(host.at(level).exists(), "{level}");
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
                host.delete(&host.guard(), &proof, || Ok(())).unwrap();
                assert!(!host.checkout().exists());
            }
        }
    }
}

/// Between the last look and the removal, at every level.
#[test]
fn a_directory_swapped_for_a_link_after_the_last_look_leads_nowhere() {
    for level in [
        "tmp",
        "tmp/temps-deployments",
        "tmp/temps-deployments/deployment-12-1700000000-0123456789ab",
        "tmp/temps-deployments/deployment-12-1700000000-0123456789ab/repository",
        "tmp/temps-deployments/deployment-12-1700000000-0123456789ab/repository/src",
    ] {
        for link in [true, false] {
            let host = Host::new();
            let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
            let inside = host
                .at(level)
                .starts_with(host.checkout().join("repository"));
            if inside && !link {
                continue;
            }
            let decoys = host.snapshot();
            let removed = host.delete(&host.guard(), &proof, || {
                std::fs::rename(host.at(level), host.at("moved")).unwrap();
                if link {
                    symlink(host.at("decoy"), host.at(level)).unwrap();
                } else {
                    fill(&host.checkout());
                    let sticky = std::fs::Permissions::from_mode(0o1777);
                    std::fs::set_permissions(host.at("tmp"), sticky).unwrap();
                }
                Ok(())
            });
            assert_eq!(removed.is_err(), !inside, "{level}: {removed:?}");
            if !link {
                assert!(
                    host.checkout().join("repository/README").exists(),
                    "{level}"
                );
            }
            let after = host.snapshot();
            for (path, text) in decoys {
                let moved = path
                    .strip_prefix(host.at(level))
                    .map(|rest| host.at("moved").join(rest));
                let now = moved.unwrap_or_else(|_| path.clone());
                // What is not below the swapped one is the checkout itself.
                if !(inside && path.starts_with(host.checkout())) || now != path {
                    assert_eq!(after.get(&now), Some(&text), "{level}: {}", now.display());
                }
            }
        }
    }
}

#[test]
fn the_last_look_decides() {
    let host = Host::new();
    let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
    let before = host.snapshot();
    let refused = host.delete(&host.guard(), &proof, || Err(KeptReason::Mounted));
    assert!(matches!(
        refused,
        Err(Refusal::Kept {
            reason: KeptReason::Mounted,
            ..
        })
    ));
    assert!(before == host.snapshot());
}

/// Nothing of the directory is open here while it is looked up in `/proc`,
/// which would show as a use of it.
#[test]
fn nothing_is_open_during_the_last_look() {
    let host = Host::new();
    let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
    let checkout = host.checkout().canonicalize().unwrap();
    host.delete(&host.guard(), &proof, || {
        for entry in std::fs::read_dir("/proc/self/fd").unwrap().flatten() {
            let target = std::fs::read_link(entry.path()).unwrap_or_default();
            assert!(!target.starts_with(&checkout), "{}", target.display());
        }
        Ok(())
    })
    .unwrap();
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
/// its mounts.
fn with_mounts(test: impl FnOnce() + Send) {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                // SAFETY: affects only this thread, which ends with the test.
                if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 {
                    println!("mounts need root; skipping");
                    return;
                }
                let private = libc::MS_REC | libc::MS_PRIVATE;
                mount(Path::new("none"), Path::new("/"), "", private);
                test();
            })
            .join()
            .unwrap();
    });
}

#[test]
fn a_mount_anywhere_is_refused() {
    with_mounts(|| {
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
            let host = Host::new();
            let before = host.proof(LegacyRoot::Checkouts, CHECKOUT);
            cover(&host);
            host.assert_refused(what, &host.guard(), &before);
            // Nor is a proof of what is mounted there of any use.
            let guard = host.guard();
            if let Ok(opened) = guard.open_to_measure(LegacyRoot::Checkouts, CHECKOUT) {
                let proof = Proof {
                    identity: opened.identity(),
                    ..before
                };
                host.assert_refused(what, &guard, &proof);
            }
        }
    });
}

/// What is mounted after the last look is neither entered nor removed.
#[test]
fn a_mount_made_after_the_last_look_is_not_entered() {
    with_mounts(|| {
        for level in ["", "repository", "repository/src"] {
            let host = Host::new();
            let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
            let removed = host.delete(&host.guard(), &proof, || {
                bind(&host.at("decoy"), &host.checkout().join(level));
                Ok(())
            });
            assert!(removed.is_err(), "{level}");
            for name in [CHECKOUT, SOURCE] {
                let file = host.at("decoy").join(name).join("repository/src/main.go");
                assert!(file.exists(), "{level}");
            }
        }
    });
}

/// `/tmp` may be a filesystem of its own, if that is all it is.
#[test]
fn a_tmp_that_is_its_own_filesystem_is_accepted_and_a_bind_mount_is_not() {
    with_mounts(|| {
        let own = |host: &Host| {
            mount(Path::new("none"), &host.at("tmp"), "tmpfs", 0);
            let sticky = std::fs::Permissions::from_mode(0o1777);
            std::fs::set_permissions(host.at("tmp"), sticky).unwrap();
            fill(&host.checkout());
        };
        let host = Host::new();
        own(&host);
        let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
        host.delete(&host.guard(), &proof, || Ok(())).unwrap();
        assert!(!host.checkout().exists() && host.at("tmp/temps-deployments").is_dir());

        // The same one, but also seen from elsewhere.
        let host = Host::new();
        own(&host);
        bind(&host.at("tmp"), &host.at("etc"));
        let proof = host.proof(LegacyRoot::Checkouts, CHECKOUT);
        host.assert_refused("mounted twice", &host.guard(), &proof);

        // A directory of another filesystem, as systemd's PrivateTmp mounts.
        let host = Host::new();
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
            std::fs::metadata(host.top.path()).unwrap().dev()
        );
    });
}

/// Nor does the job that created a directory enter what is mounted in it.
#[test]
fn a_job_removes_its_directory_but_nothing_mounted_in_it() {
    with_mounts(|| {
        let host = Host::new();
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
        assert!(!dir.path().join("removable").exists());
    });
}
